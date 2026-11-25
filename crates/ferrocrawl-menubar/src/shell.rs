//! The AppKit shell: status item, menu, settings window, and the threads that feed them. It
//! decides nothing; texts, rules and commands come from the library.

use std::borrow::Cow;
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use clap::Parser;
use fc_service::{Agent, Paths, Service, State};
use ferrocrawl_menubar::agents::{self, Target};
use ferrocrawl_menubar::icon;
use ferrocrawl_menubar::ipc::{self, Effect};
use ferrocrawl_menubar::menu::{Action, Entry, Glyph, Snapshot};
use ferrocrawl_menubar::probe::Dependencies;
use ferrocrawl_menubar::runner::{self, Finished, Job};
use ferrocrawl_menubar::settings::Loaded;
use serde_json::{Value, json};
use tray_icon::menu::{
    CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu,
};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS as _};
use winit::window::{Window, WindowId};
use wry::http::{Request, Response};
use wry::{NewWindowResponse, WebView, WebViewBuilder};

/// Controls the ferrocrawl service from the macOS menu bar.
#[derive(Debug, Parser)]
#[command(name = "ferrocrawl-menubar", version)]
struct Options {
    /// Configuration of the service (default: the per-user file).
    #[arg(long, env = "FERROCRAWL_CONFIG")]
    config: Option<PathBuf>,
    /// The ferrocrawl binary (default: beside this one, then the usual install directories).
    #[arg(long)]
    ferrocrawl: Option<PathBuf>,
    /// launchd label of the service.
    #[arg(long, hide = true, default_value = fc_service::LABEL)]
    label: String,
    /// Write the application icon's images to this directory and exit (used when packaging).
    #[arg(long, hide = true)]
    export_iconset: Option<PathBuf>,
    /// Create the status item, open the settings window, print what both show as JSON and exit
    /// (used to check the app without a person looking at it).
    #[arg(long, hide = true)]
    self_test: bool,
}

/// What other threads and AppKit callbacks send to the event loop.
#[derive(Debug)]
enum Event {
    Snapshot(Box<Snapshot>),
    Finished(Finished),
    Menu(MenuId),
    /// The pointer reached the status item: refresh before the menu opens.
    Hover,
    Ipc {
        page: String,
        body: String,
    },
    /// Claude Code was asked to add the server.
    Added(Result<String, String>),
    /// What the settings page shows, or why the self-test failed.
    SelfTest(Result<String, String>),
}

pub fn main() -> ExitCode {
    let options = Options::parse();
    let result = match &options.export_iconset {
        Some(dir) => export_iconset(dir),
        None => run(options),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(options: Options) -> Result<(), String> {
    let paths = Paths::for_user().map_err(|e| e.to_string())?;
    paths.prepare().map_err(|e| e.to_string())?;
    // One menu bar icon per user. The lock lasts as long as this process.
    let lock = File::create(paths.state_dir.join("menubar.lock")).map_err(|e| e.to_string())?;
    if lock.try_lock().is_err() {
        eprintln!("ferrocrawl-menubar is already running");
        return Ok(());
    }
    let own_exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let binary = options
        .ferrocrawl
        .and_then(|path| std::path::absolute(path).ok())
        .or_else(|| runner::find_binary(&own_exe, &paths.home));
    let config = options
        .config
        .and_then(|path| std::path::absolute(path).ok())
        .unwrap_or_else(|| paths.config_file.clone());
    let service = Service {
        exe: binary.clone().unwrap_or_default(),
        label: options.label,
        paths,
    };

    let event_loop = EventLoop::<Event>::with_user_event()
        .with_activation_policy(ActivationPolicy::Accessory)
        .with_activate_ignoring_other_apps(false)
        .with_default_menu(false)
        .build()
        .map_err(|e| e.to_string())?;
    let proxy = event_loop.create_proxy();
    if options.self_test {
        let late = proxy.clone();
        std::thread::Builder::new()
            .name("self-test".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_secs(30));
                let _ = late.send_event(Event::SelfTest(Err(
                    "the settings page did not load within 30 s".into(),
                )));
            })
            .map_err(|e| e.to_string())?;
    }
    let menu_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let _ = menu_proxy.send_event(Event::Menu(event.id));
    }));
    let tray_proxy = proxy.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if matches!(event, TrayIconEvent::Enter { .. }) {
            let _ = tray_proxy.send_event(Event::Hover);
        }
    }));

    let context = Arc::new(Context {
        service,
        binary,
        own_exe,
        shared: Mutex::new(Shared { config, busy: None }),
    });
    let (wake, woken) = channel();
    let poller = Arc::clone(&context);
    let poll_proxy = proxy.clone();
    std::thread::Builder::new()
        .name("status".into())
        .spawn(move || poll(&poller, &poll_proxy, &woken))
        .map_err(|e| e.to_string())?;

    let mut app = App {
        context,
        proxy,
        wake,
        snapshot: None,
        tray: None,
        rows: Vec::new(),
        glyph: None,
        window: None,
        tab: "settings",
        doctor: "Not run yet.".into(),
        activity: "Nothing yet.".into(),
        self_test: options.self_test.then_some(Ok(())),
        _main_menu: None,
    };
    event_loop.run_app(&mut app).map_err(|e| e.to_string())?;
    app.self_test.unwrap_or(Ok(()))
}

/// What both the event loop and the worker threads use.
struct Context {
    service: Service,
    binary: Option<PathBuf>,
    own_exe: PathBuf,
    shared: Mutex<Shared>,
}

struct Shared {
    /// The running service's configuration, else the last one seen.
    config: PathBuf,
    busy: Option<Job>,
}

impl Context {
    fn shared(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn config(&self) -> PathBuf {
        self.shared().config.clone()
    }

    /// The login item that shows this app.
    fn app_agent(&self) -> Agent {
        let label = if self.service.label == fc_service::LABEL {
            fc_service::MENUBAR_LABEL.to_string()
        } else {
            format!("{}-menubar", self.service.label)
        };
        let paths = &self.service.paths;
        Agent {
            label,
            program: vec![self.own_exe.to_string_lossy().into_owned()],
            workdir: paths.home.clone(),
            env: paths.login_env(),
            log: paths.log_dir.join("menubar.log"),
            restart_on_failure: false,
            exit_timeout: 5,
        }
    }

    fn snapshot(&self, dependencies: &Dependencies) -> Snapshot {
        let config = self.config();
        let mut status = self.service.status(&config).map_err(|e| e.to_string());
        let mut configured_url = String::new();
        if let Ok(status) = &mut status {
            self.shared().config.clone_from(&status.config);
            match Loaded::read(&status.config) {
                Ok(loaded) => {
                    // A stopped service's configuration says whether it will ask for a key.
                    status
                        .auth
                        .get_or_insert(!loaded.config.server.api_keys.is_empty());
                    configured_url = loaded.config.server.public_base_url;
                }
                // The window shows what is wrong and opens the file in an editor.
                Err(_) => {
                    status
                        .problem
                        .get_or_insert("The config file has a mistake: open Settings…".into());
                }
            }
        }
        Snapshot {
            status,
            dependencies: dependencies.clone(),
            binary: self.binary.clone(),
            configured_url,
            home: self.service.paths.home.clone(),
            busy: self.shared().busy,
            app_login: self.app_agent().is_installed(&self.service.paths),
            claude: agents::find_claude(&self.service.paths.home).is_some(),
        }
    }
}

/// Feed the event loop: status every few seconds (faster during a change), dependencies rarely.
fn poll(context: &Context, proxy: &EventLoopProxy<Event>, woken: &Receiver<()>) {
    const DEPENDENCIES_EVERY: Duration = Duration::from_secs(60);
    let mut dependencies = Dependencies::default();
    let mut probed: Option<(Instant, PathBuf)> = None;
    loop {
        let snapshot = context.snapshot(&dependencies);
        let changing = snapshot.busy.is_some()
            || snapshot
                .status
                .as_ref()
                .is_ok_and(|s| matches!(s.state, State::Starting | State::Stopping));
        if proxy
            .send_event(Event::Snapshot(Box::new(snapshot)))
            .is_err()
        {
            return;
        }
        let config = context.config();
        let fresh = probed
            .as_ref()
            .is_some_and(|(at, path)| at.elapsed() < DEPENDENCIES_EVERY && *path == config);
        if !fresh {
            let parsed = Loaded::read(&config)
                .map(|loaded| loaded.config)
                .unwrap_or_default();
            dependencies = Dependencies::probe(&parsed, &context.service.paths.home);
            probed = Some((Instant::now(), config));
            continue;
        }
        let wait = Duration::from_secs(if changing { 1 } else { 5 });
        match woken.recv_timeout(wait) {
            Ok(()) => while woken.try_recv().is_ok() {},
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// A live menu entry, in the order of the model.
enum Row {
    Text(MenuItem),
    Item(MenuItem, Action),
    Check(CheckMenuItem, Action),
    Submenu(Vec<Row>),
    Separator,
}

struct SettingsWindow {
    logic: ipc::Window,
    // Dropped before the window it lives in.
    webview: WebView,
    window: Window,
}

struct App {
    context: Arc<Context>,
    proxy: EventLoopProxy<Event>,
    wake: Sender<()>,
    snapshot: Option<Snapshot>,
    tray: Option<TrayIcon>,
    rows: Vec<Row>,
    glyph: Option<Glyph>,
    window: Option<SettingsWindow>,
    tab: &'static str,
    doctor: String,
    activity: String,
    /// `Some` in a self-test: how it went so far.
    self_test: Option<Result<(), String>>,
    _main_menu: Option<Menu>,
}

impl ApplicationHandler<Event> for App {
    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        if cause != StartCause::Init {
            return;
        }
        if let Err(e) = self.install() {
            eprintln!("error: the status item can't be created: {e}");
            self.self_test = self.self_test.take().map(|_| Err(e));
            event_loop.exit();
        } else if self.self_test.is_some() {
            self.show(event_loop, "settings");
        }
    }

    fn resumed(&mut self, _: &ActiveEventLoop) {}

    fn window_event(&mut self, _: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if let WindowEvent::Resized(size) = event
            && let Some(window) = self.window.as_ref().filter(|w| w.window.id() == id)
        {
            let _ = window.webview.set_bounds(wry::Rect {
                position: wry::dpi::PhysicalPosition::new(0, 0).into(),
                size: wry::dpi::PhysicalSize::new(size.width, size.height).into(),
            });
        }
        if matches!(event, WindowEvent::CloseRequested)
            && self.window.as_ref().is_some_and(|w| w.window.id() == id)
        {
            self.window = None;
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: Event) {
        match event {
            Event::Snapshot(snapshot) => self.update(*snapshot),
            Event::Hover => self.refresh(),
            Event::Finished(finished) => self.finished(event_loop, finished),
            Event::Menu(id) => {
                if let Some(action) = find_action(&self.rows, &id) {
                    self.act(event_loop, action);
                }
            }
            Event::Ipc { page, body } => self.message(&page, &body),
            Event::Added(result) => {
                self.activity = match result {
                    Ok(said) => format!(
                        "{said}\n\nNew Claude Code sessions have the ferrocrawl tools. Sessions that are open now need a restart."
                    ),
                    Err(said) => format!("Claude Code did not add the server:\n{said}"),
                };
                self.show(event_loop, "activity");
            }
            Event::SelfTest(result) => {
                let report = result.map(|page| {
                    let page: Value = serde_json::from_str(&page).unwrap_or(Value::Null);
                    json!({
                        "statusItem": self.tray.is_some(),
                        "menu": texts(&self.rows),
                        "settings": page,
                    })
                });
                self.self_test = Some(report.map(|report| println!("{report}")));
                event_loop.exit();
            }
        }
    }
}

impl App {
    fn install(&mut self) -> Result<(), String> {
        // Without an Edit menu, Cmd-C and Cmd-V do nothing in the settings window.
        let edit = Submenu::with_items(
            "Edit",
            true,
            &[
                &PredefinedMenuItem::undo(None),
                &PredefinedMenuItem::redo(None),
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::cut(None),
                &PredefinedMenuItem::copy(None),
                &PredefinedMenuItem::paste(None),
                &PredefinedMenuItem::select_all(None),
            ],
        )
        .map_err(|e| e.to_string())?;
        let file = Submenu::with_items("Window", true, &[&PredefinedMenuItem::close_window(None)])
            .map_err(|e| e.to_string())?;
        let app = Submenu::new("Ferrocrawl", true);
        let main_menu = Menu::with_items(&[&app, &file, &edit]).map_err(|e| e.to_string())?;
        main_menu.init_for_nsapp();
        self._main_menu = Some(main_menu);

        let snapshot = self.context.snapshot(&Dependencies::default());
        let menu = Menu::new();
        self.rows = build(&menu, &snapshot.menu()).map_err(|e| e.to_string())?;
        let tray = TrayIconBuilder::new()
            .with_id("ferrocrawl")
            .with_menu(Box::new(menu))
            .with_icon_templated(status_icon(snapshot.glyph())?)
            .with_tooltip("Ferrocrawl")
            .build()
            .map_err(|e| e.to_string())?;
        self.tray = Some(tray);
        self.update(snapshot);
        Ok(())
    }

    fn update(&mut self, snapshot: Snapshot) {
        apply(&self.rows, &snapshot.menu());
        let glyph = snapshot.glyph();
        if self.glyph != Some(glyph)
            && let Some(tray) = &self.tray
            && let Ok(icon) = status_icon(glyph)
        {
            let _ = tray.set_icon_templated(Some(icon));
            self.glyph = Some(glyph);
        }
        self.snapshot = Some(snapshot);
    }

    fn refresh(&self) {
        let _ = self.wake.send(());
    }

    fn act(&mut self, event_loop: &ActiveEventLoop, action: Action) {
        let config = self.context.config();
        let paths = &self.context.service.paths;
        match action {
            Action::Run(job) => self.start_job(job),
            Action::OpenUrl => {
                if let Some(url) = self.url().filter(|u| is_web_url(u)) {
                    open(&[url.as_ref()]);
                }
            }
            Action::CopyUrl => {
                if let Some(url) = self.url() {
                    copy(&url);
                }
            }
            Action::AddToClaude => self.add_to_claude(),
            Action::CopyKeyHelp => self.copy_for_agent(|t| t.key_help()),
            Action::CopyClaudeCommand => self.copy_for_agent(|t| t.claude_command()),
            Action::CopyMcpJson => self.copy_for_agent(|t| t.mcp_json()),
            Action::Doctor => {
                self.show(event_loop, "doctor");
                self.start_job(Job::Doctor);
            }
            Action::OpenLog => open(&[paths.log_file().as_ref()]),
            Action::ShowLogFolder => open(&[paths.log_dir.as_ref()]),
            Action::Settings => self.show(event_loop, "settings"),
            Action::EditConfig => self.edit_config(&config),
            Action::ToggleLogin => {
                let on = self
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.status.as_ref().ok())
                    .is_some_and(|s| s.start_at_login);
                self.start_job(if on { Job::Disable } else { Job::Enable });
            }
            Action::ToggleAppLogin => {
                let agent = self.context.app_agent();
                let result = if agent.is_installed(paths) {
                    std::fs::remove_file(paths.launch_agent(&agent.label))
                        .map_err(|e| e.to_string())
                } else {
                    agent.install(paths).map(drop).map_err(|e| e.to_string())
                };
                if let Err(message) = result {
                    self.activity = message;
                    self.show(event_loop, "activity");
                }
                self.refresh();
            }
            Action::Quit => event_loop.exit(),
        }
    }

    fn url(&self) -> Option<String> {
        self.snapshot.as_ref().map(|s| s.url().to_string())
    }

    fn target<'a>(&'a self, snapshot: &'a Snapshot) -> Target<'a> {
        Target {
            binary: self
                .context
                .binary
                .as_deref()
                .unwrap_or(Path::new("ferrocrawl")),
            url: snapshot.url(),
            auth: snapshot.needs_key(),
        }
    }

    fn copy_for_agent(&self, text: impl Fn(Target<'_>) -> String) {
        if let Some(snapshot) = &self.snapshot {
            copy(&text(self.target(snapshot)));
        }
    }

    fn add_to_claude(&mut self) {
        let home = self.context.service.paths.home.clone();
        let (Some(snapshot), Some(claude)) = (&self.snapshot, agents::find_claude(&home)) else {
            return;
        };
        let args = self.target(snapshot).claude_args();
        self.activity = "Adding to Claude Code…".into();
        self.push_texts(false);
        let proxy = self.proxy.clone();
        let spawned = std::thread::Builder::new()
            .name("claude".into())
            .spawn(move || {
                let result = agents::add_to_claude(&claude, &args, &home);
                let _ = proxy.send_event(Event::Added(result));
            });
        if let Err(e) = spawned {
            self.activity = e.to_string();
        }
    }

    fn edit_config(&mut self, config: &Path) {
        if *config == self.context.service.paths.config_file {
            let _ = self.context.service.paths.ensure_config();
        }
        open(&["-t".as_ref(), config.as_ref()]);
    }

    fn start_job(&mut self, job: Job) {
        let Some(binary) = self.context.binary.clone() else {
            return;
        };
        {
            let mut shared = self.context.shared();
            if shared.busy.is_some() {
                return;
            }
            shared.busy = Some(job);
        }
        if job == Job::Doctor {
            self.doctor = "Running…".into();
        } else {
            self.activity = job.progress().into();
        }
        self.push_texts(false);
        let context = Arc::clone(&self.context);
        let proxy = self.proxy.clone();
        let spawned = std::thread::Builder::new()
            .name("command".into())
            .spawn(move || {
                let config = context.config();
                let finished = runner::run(&binary, &config, &context.service.label, job);
                context.shared().busy = None;
                let _ = proxy.send_event(Event::Finished(finished));
            });
        if spawned.is_err() {
            self.context.shared().busy = None;
        }
        self.refresh();
    }

    fn finished(&mut self, event_loop: &ActiveEventLoop, finished: Finished) {
        if finished.job == Job::Doctor {
            self.doctor = finished.output;
            self.push_texts(false);
        } else {
            self.activity = finished.output;
            // Failures come forward; successes are visible in the menu.
            if finished.ok {
                self.push_texts(matches!(finished.job, Job::Restart | Job::Start));
            } else {
                self.show(event_loop, "activity");
            }
        }
        self.refresh();
    }

    /// Open the window, or bring it forward, on a tab.
    fn show(&mut self, event_loop: &ActiveEventLoop, tab: &'static str) {
        self.tab = tab;
        if self.window.is_none() {
            match self.open_window(event_loop) {
                Ok(window) => self.window = Some(window),
                Err(e) => {
                    eprintln!("error: the settings window can't be opened: {e}");
                    return;
                }
            }
        }
        self.push(&json!({ "event": "show", "tab": tab }));
        self.push_texts(false);
        if let Some(window) = &self.window {
            window.window.set_minimized(false);
            window.window.focus_window();
        }
    }

    fn open_window(&self, event_loop: &ActiveEventLoop) -> Result<SettingsWindow, String> {
        let window = event_loop
            .create_window(
                Window::default_attributes()
                    .with_title("Ferrocrawl")
                    .with_inner_size(LogicalSize::new(720.0, 680.0))
                    .with_min_inner_size(LogicalSize::new(560.0, 400.0)),
            )
            .map_err(|e| e.to_string())?;
        let proxy = self.proxy.clone();
        let size = window.inner_size();
        let webview = WebViewBuilder::new()
            .with_bounds(wry::Rect {
                position: wry::dpi::PhysicalPosition::new(0, 0).into(),
                size: wry::dpi::PhysicalSize::new(size.width, size.height).into(),
            })
            .with_custom_protocol("ferrocrawl".into(), |_, request| serve(&request))
            .with_url(ipc::PAGE)
            .with_navigation_handler(|url| ipc::may_navigate(&url))
            .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
            .with_download_started_handler(|_, _| false)
            .with_incognito(true)
            .with_devtools(false)
            .with_general_autofill_enabled(false)
            .with_ipc_handler(move |request: Request<String>| {
                let _ = proxy.send_event(Event::Ipc {
                    page: request.uri().to_string(),
                    body: request.into_body(),
                });
            })
            // Keep winit's content view: its focus callbacks require that view's instance data.
            .build_as_child(&window)
            .map_err(|e| e.to_string())?;
        Ok(SettingsWindow {
            logic: ipc::Window::new(&self.context.config()),
            webview,
            window,
        })
    }

    fn message(&mut self, page: &str, body: &str) {
        let request = match ipc::parse(page, body) {
            Ok(request) => request,
            Err(reason) => {
                eprintln!("settings window: {reason}");
                return;
            }
        };
        let config = self.context.config();
        let loading = request == ipc::Request::Load {};
        let Some(window) = &mut self.window else {
            return;
        };
        if loading && window.logic.config() != config {
            // Another configuration is in use since the window opened.
            window.logic = ipc::Window::new(&config);
        }
        let (event, effect) = window.logic.handle(request);
        if let Some(mut event) = event {
            if effect == Some(Effect::ConfigSaved) {
                event["running"] = json!(self.is_running());
            }
            self.push(&event);
        }
        if loading {
            self.push(&json!({ "event": "show", "tab": self.tab }));
            self.push_texts(false);
            if self.self_test.is_some() {
                self.report_page();
            }
        }
        match effect {
            Some(Effect::Copy(text)) => {
                copy(&text);
                self.push(&json!({ "event": "copied" }));
            }
            Some(Effect::Restart) => self.start_job(Job::Restart),
            Some(Effect::Doctor) => self.start_job(Job::Doctor),
            Some(Effect::OpenConfig) => self.edit_config(&config),
            Some(Effect::ConfigSaved) => self.refresh(),
            None => {}
        }
    }

    /// Self-test: ask the page what it rendered, after the events pushed so far.
    fn report_page(&self) {
        const WHAT: &str = "({ \
            groups: document.querySelectorAll('#groups > fieldset').length, \
            bind: (document.getElementById('f-server-bind') || {}).value, \
            path: document.getElementById('path').textContent, \
            saveEnabled: !document.getElementById('save').disabled, \
            settingsShown: !document.getElementById('panel-settings').hidden })";
        let proxy = self.proxy.clone();
        let asked = self.window.as_ref().map(|window| {
            window
                .webview
                .evaluate_script_with_callback(WHAT, move |page| {
                    let _ = proxy.send_event(Event::SelfTest(Ok(page)));
                })
        });
        if let Some(Err(e)) = asked {
            let _ = self.proxy.send_event(Event::SelfTest(Err(e.to_string())));
        }
    }

    fn is_running(&self) -> bool {
        self.snapshot
            .as_ref()
            .and_then(|s| s.status.as_ref().ok())
            .is_some_and(|s| s.state != State::Stopped)
    }

    fn push(&self, event: &Value) {
        if let Some(window) = &self.window
            && let Err(e) = window.webview.evaluate_script(&ipc::script(event))
        {
            eprintln!("settings window: {e}");
        }
    }

    fn push_texts(&self, applied: bool) {
        let busy = self.context.shared().busy.is_some();
        self.push(&json!({ "event": "doctor", "text": self.doctor, "busy": busy }));
        self.push(&json!({
            "event": "activity", "text": self.activity, "busy": busy, "applied": applied,
        }));
    }
}

/// Answer the settings window's requests: bundled files, and nothing else.
fn serve(request: &Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
    let uri = request.uri();
    let found = (uri.host() == Some("settings"))
        .then(|| ipc::asset(uri.path()))
        .flatten();
    let (status, kind, body) = match found {
        Some((kind, text)) => (200, kind, text),
        None => (404, "text/plain", ""),
    };
    let mut response = Response::new(Cow::Borrowed(body.as_bytes()));
    *response.status_mut() =
        wry::http::StatusCode::from_u16(status).unwrap_or(wry::http::StatusCode::NOT_FOUND);
    let headers = response.headers_mut();
    for (name, value) in [
        ("content-type", kind),
        ("content-security-policy", ipc::CONTENT_SECURITY_POLICY),
        ("x-content-type-options", "nosniff"),
        ("cache-control", "no-store"),
    ] {
        headers.insert(name, wry::http::HeaderValue::from_static(value));
    }
    response
}

/// Create menu items for the model. Works for the menu and its submenus.
trait Container {
    fn add(&self, item: &dyn tray_icon::menu::IsMenuItem) -> tray_icon::menu::Result<()>;
}

impl Container for Menu {
    fn add(&self, item: &dyn tray_icon::menu::IsMenuItem) -> tray_icon::menu::Result<()> {
        self.append(item)
    }
}

impl Container for Submenu {
    fn add(&self, item: &dyn tray_icon::menu::IsMenuItem) -> tray_icon::menu::Result<()> {
        self.append(item)
    }
}

fn build(menu: &dyn Container, entries: &[Entry]) -> tray_icon::menu::Result<Vec<Row>> {
    entries
        .iter()
        .map(|entry| {
            Ok(match entry {
                Entry::Info(label) => {
                    let item = MenuItem::new(label, false, None);
                    menu.add(&item)?;
                    Row::Text(item)
                }
                Entry::Item {
                    action,
                    label,
                    enabled,
                } => {
                    let item = MenuItem::new(label, *enabled, None);
                    menu.add(&item)?;
                    Row::Item(item, *action)
                }
                Entry::Check {
                    action,
                    label,
                    enabled,
                    checked,
                } => {
                    let item = CheckMenuItem::new(label, *enabled, *checked, None);
                    menu.add(&item)?;
                    Row::Check(item, *action)
                }
                Entry::Submenu { label, entries } => {
                    let submenu = Submenu::new(label, true);
                    menu.add(&submenu)?;
                    let rows = build(&submenu, entries)?;
                    Row::Submenu(rows)
                }
                Entry::Separator => {
                    menu.add(&PredefinedMenuItem::separator())?;
                    Row::Separator
                }
            })
        })
        .collect()
}

fn apply(rows: &[Row], entries: &[Entry]) {
    let update = |item: &MenuItem, label: &str, enabled: bool| {
        if item.text() != label {
            item.set_text(label);
        }
        if item.is_enabled() != enabled {
            item.set_enabled(enabled);
        }
    };
    for (row, entry) in rows.iter().zip(entries) {
        match (row, entry) {
            (Row::Text(item), Entry::Info(label)) => update(item, label, false),
            (Row::Item(item, _), Entry::Item { label, enabled, .. }) => {
                update(item, label, *enabled);
            }
            (
                Row::Check(item, _),
                Entry::Check {
                    label,
                    enabled,
                    checked,
                    ..
                },
            ) => {
                if item.text() != *label {
                    item.set_text(label);
                }
                item.set_enabled(*enabled);
                item.set_checked(*checked);
            }
            (Row::Submenu(rows), Entry::Submenu { entries, .. }) => apply(rows, entries),
            _ => {}
        }
    }
}

/// The texts of the live menu items, submenus included.
fn texts(rows: &[Row]) -> Vec<String> {
    rows.iter()
        .flat_map(|row| match row {
            Row::Text(item) | Row::Item(item, _) => vec![item.text()],
            Row::Check(item, _) => vec![item.text()],
            Row::Submenu(rows) => texts(rows),
            Row::Separator => Vec::new(),
        })
        .collect()
}

fn find_action(rows: &[Row], id: &MenuId) -> Option<Action> {
    rows.iter().find_map(|row| match row {
        Row::Item(item, action) if item.id() == id => Some(*action),
        Row::Check(item, action) if item.id() == id => Some(*action),
        Row::Submenu(rows) => find_action(rows, id),
        _ => None,
    })
}

fn status_icon(glyph: Glyph) -> Result<Icon, String> {
    // 18 points at 2x.
    const SIZE: u32 = 36;
    Icon::from_rgba(icon::status_item(glyph, SIZE), SIZE, SIZE).map_err(|e| e.to_string())
}

fn is_web_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// Hand a file or URL to macOS.
fn open(args: &[&std::ffi::OsStr]) {
    let mut command = Command::new("/usr/bin/open");
    command.args(args);
    if let Err(e) = fc_service::run_bounded(command, Duration::from_secs(10)) {
        eprintln!("open: {e}");
    }
}

fn copy(text: &str) {
    let result = Command::new("/usr/bin/pbcopy")
        .env("LC_CTYPE", "UTF-8")
        .stdin(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(text.as_bytes())?;
            }
            child.wait()
        });
    if let Err(e) = result {
        eprintln!("copy: {e}");
    }
}

/// Write the images `iconutil` turns into the application icon.
fn export_iconset(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    for points in [16, 32, 128, 256, 512] {
        for (scale, suffix) in [(1, ""), (2, "@2x")] {
            let size = points * scale;
            let file = dir.join(format!("icon_{points}x{points}{suffix}.png"));
            image::RgbaImage::from_raw(size, size, icon::application(size))
                .ok_or("wrong image size")?
                .save(&file)
                .map_err(|e| format!("{}: {e}", file.display()))?;
        }
    }
    Ok(())
}

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, anyhow, bail};
use collections::HashMap;
use editor::{Editor, EditorEvent, actions::MoveToEnd};
use fs::Fs;
use futures::{
    FutureExt as _,
    channel::oneshot,
    future::{Either, Shared, select},
    pin_mut,
};
use gpui::{
    App, AppContext as _, Context, Empty, Entity, EventEmitter, FocusHandle, Focusable, Global,
    IntoElement, ParentElement, Render, SharedString, Styled, Subscription, Task, WeakEntity,
    Window, actions, div,
};
use project::project_settings::{NixEnvironmentSettings, ProjectSettings};
use serde::Deserialize;
use settings::Settings as _;
use ui::{
    Button, ContextMenu, Icon, IconName, IconSize, Label, LabelSize, Tooltip, prelude::*,
    right_click_menu,
};
use util::command::new_command;
use workspace::{
    HideStatusItem, Item, SplitDirection, StatusItemView, Workspace,
    item::ItemHandle,
    notifications::{NotificationId, simple_message_notification::MessageNotification},
};

actions!(
    nix_environment,
    [
        /// Reloads the Nix development environment for the current workspace.
        ReloadNixEnvironment,
        /// Cancels an in-progress Nix development environment reload.
        CancelNixEnvironmentReload,
        /// Opens the Nix development environment build logs.
        OpenNixEnvironmentLogs,
        /// Deactivates the Nix development environment for the current workspace.
        DeactivateNixEnvironment,
    ]
);

const MAX_LOG_LINES: usize = 5_000;

#[derive(Clone, Debug, Default)]
pub enum NixEnvironmentState {
    #[default]
    Idle,
    Loading,
    Ready(HashMap<String, String>),
    Failed(String),
    Deactivated,
}

pub enum NixEnvironmentEvent {
    StateChanged { root: PathBuf },
    LogsChanged { root: PathBuf },
}

impl EventEmitter<NixEnvironmentEvent> for NixEnvironmentStore {}

pub struct GlobalNixEnvironmentStore(pub Entity<NixEnvironmentStore>);

impl Global for GlobalNixEnvironmentStore {}

#[derive(Default)]
struct LogBuffer {
    lines: VecDeque<String>,
    truncated: bool,
}

impl LogBuffer {
    fn push(&mut self, text: &str) {
        for line in text.lines() {
            if self.lines.len() >= MAX_LOG_LINES {
                self.lines.pop_front();
                self.truncated = true;
            }
            self.lines.push_back(line.to_string());
        }
    }

    fn text(&self) -> String {
        let mut text = String::new();
        if self.truncated {
            text.push_str("... earlier log lines were truncated ...\n");
        }
        for line in &self.lines {
            text.push_str(line);
            text.push('\n');
        }
        text
    }
}

#[derive(Clone)]
pub enum NixEnvironmentLoadResult {
    Loaded(HashMap<String, String>),
    Failed,
    Cancelled,
}

struct NixEnvironmentLoadTask {
    task: Shared<Task<NixEnvironmentLoadResult>>,
    _cancel: oneshot::Sender<()>,
    previous_state: NixEnvironmentState,
}

#[derive(Default)]
pub struct NixEnvironmentStore {
    states: HashMap<PathBuf, NixEnvironmentState>,
    logs: HashMap<PathBuf, LogBuffer>,
    generations: HashMap<PathBuf, usize>,
    tasks: HashMap<PathBuf, NixEnvironmentLoadTask>,
}

impl NixEnvironmentStore {
    pub fn global(cx: &App) -> Entity<Self> {
        cx.global::<GlobalNixEnvironmentStore>().0.clone()
    }

    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalNixEnvironmentStore>()
            .map(|store| store.0.clone())
    }

    pub fn state(&self, root: &Path) -> NixEnvironmentState {
        self.states.get(root).cloned().unwrap_or_default()
    }

    pub fn logs(&self, root: &Path) -> String {
        self.logs.get(root).map(LogBuffer::text).unwrap_or_default()
    }

    pub fn load(
        &mut self,
        root: PathBuf,
        cx: &mut Context<Self>,
    ) -> Shared<Task<NixEnvironmentLoadResult>> {
        if let Some(task) = self.tasks.get(&root) {
            return task.task.clone();
        }

        let settings = ProjectSettings::get_global(cx).nix_environment.clone();
        let fs = <dyn Fs>::global(cx).clone();
        let generation = self.generations.entry(root.clone()).or_insert(0);
        *generation += 1;
        let generation = *generation;

        let previous_state = self.state(&root);
        self.states
            .insert(root.clone(), NixEnvironmentState::Loading);
        self.logs.insert(root.clone(), LogBuffer::default());
        cx.emit(NixEnvironmentEvent::StateChanged { root: root.clone() });
        cx.emit(NixEnvironmentEvent::LogsChanged { root: root.clone() });

        let (cancel_sender, cancel_receiver) = oneshot::channel::<()>();

        let task = cx
            .spawn({
                let root = root.clone();
                async move |this, cx| {
                    let result = {
                        let load =
                            cx.background_spawn(load_environment(root.clone(), settings, fs));
                        pin_mut!(load);
                        pin_mut!(cancel_receiver);
                        match select(load, cancel_receiver).await {
                            Either::Left((result, _)) => Some(result),
                            Either::Right(_) => None,
                        }
                    };

                    this.update(cx, |this, cx| {
                        if this.generations.get(&root).copied() != Some(generation) {
                            return NixEnvironmentLoadResult::Cancelled;
                        }

                        let Some(result) = result else {
                            return NixEnvironmentLoadResult::Cancelled;
                        };

                        let outcome = match result {
                            Ok(outcome) => {
                                let log = this.logs.entry(root.clone()).or_default();
                                log.push(&outcome.log);
                                this.states.insert(
                                    root.clone(),
                                    NixEnvironmentState::Ready(outcome.env.clone()),
                                );
                                NixEnvironmentLoadResult::Loaded(outcome.env)
                            }
                            Err(error) => {
                                let log = this.logs.entry(root.clone()).or_default();
                                log.push(&format!("{error:#}"));
                                this.states.insert(
                                    root.clone(),
                                    NixEnvironmentState::Failed(format!("{error:#}")),
                                );
                                NixEnvironmentLoadResult::Failed
                            }
                        };

                        this.tasks.remove(&root);
                        cx.emit(NixEnvironmentEvent::LogsChanged { root: root.clone() });
                        cx.emit(NixEnvironmentEvent::StateChanged { root: root.clone() });
                        outcome
                    })
                    .unwrap_or(NixEnvironmentLoadResult::Cancelled)
                }
            })
            .shared();

        self.tasks.insert(
            root,
            NixEnvironmentLoadTask {
                task: task.clone(),
                _cancel: cancel_sender,
                previous_state,
            },
        );
        task
    }

    pub fn cancel_load(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        if !matches!(self.state(&root), NixEnvironmentState::Loading) {
            return;
        }
        let Some(load) = self.tasks.remove(&root) else {
            return;
        };
        self.generations.remove(&root);
        self.states.insert(root.clone(), load.previous_state);
        cx.emit(NixEnvironmentEvent::StateChanged { root });
    }

    pub fn deactivate(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        self.generations.remove(&root);
        self.tasks.remove(&root);
        self.states
            .insert(root.clone(), NixEnvironmentState::Deactivated);
        cx.emit(NixEnvironmentEvent::StateChanged { root });
    }
}

struct LoadOutcome {
    env: HashMap<String, String>,
    log: String,
}

async fn load_environment(
    root: PathBuf,
    settings: NixEnvironmentSettings,
    fs: Arc<dyn Fs>,
) -> anyhow::Result<LoadOutcome> {
    if !settings.enabled {
        bail!("Nix environment management is disabled");
    }
    if cfg!(target_os = "windows") {
        bail!("Nix environments are not supported on Windows");
    }

    let flake_dir = settings
        .flake_path
        .as_ref()
        .map(|path| root.join(path))
        .unwrap_or_else(|| root.clone());
    let flake_path = flake_dir.join("flake.nix");
    let shell_path = flake_dir.join("shell.nix");
    let has_flake = fs.is_file(&flake_path).await;
    let has_shell = fs.is_file(&shell_path).await;

    if settings.command.is_none() && !has_flake && !has_shell {
        bail!("No flake.nix or shell.nix found in {}", flake_dir.display());
    }

    let mut log = String::new();
    let env = if let Some(command) = &settings.command {
        let parts = shlex::split(command).context("parsing nix_environment.command")?;
        let Some((program, args)) = parts.split_first() else {
            bail!("nix_environment.command is empty");
        };
        log.push_str(&format!("$ {command}\n"));
        let output = run_command(program, args, &flake_dir)
            .await
            .with_context(|| format!("running {program}"))?;
        append_stderr(&mut log, &output);
        if !output.status.success() {
            bail!("Environment command failed: {}", output.status);
        }
        let env = parse_env_nul(&output.stdout);
        log.push_str(&format!("captured {} environment variables\n", env.len()));
        env
    } else if has_flake {
        match run_print_dev_env(&flake_dir, &settings.extra_args, &mut log).await {
            Ok(env) => env,
            Err(error) => {
                log.push_str(&format!(
                    "nix print-dev-env failed, falling back to nix develop: {error:#}\n"
                ));
                run_develop_env(&flake_dir, &settings.extra_args, &mut log).await?
            }
        }
    } else {
        run_shell_env(&flake_dir, &settings.extra_args, &mut log).await?
    };

    Ok(LoadOutcome {
        env: merge_with_process_environment(env),
        log,
    })
}

async fn run_print_dev_env(
    flake_dir: &Path,
    extra_args: &[String],
    log: &mut String,
) -> anyhow::Result<HashMap<String, String>> {
    let mut args = vec!["print-dev-env".to_string(), "--json".to_string()];
    args.extend(extra_args.iter().cloned());
    args.push(flake_dir.display().to_string());
    log.push_str(&format!("$ nix {}\n", args.join(" ")));
    let output = run_command("nix", &args, flake_dir).await?;
    append_stderr(log, &output);
    if !output.status.success() {
        bail!("nix print-dev-env failed: {}", output.status);
    }
    let env = parse_print_dev_env(&output.stdout)?;
    log.push_str(&format!("captured {} environment variables\n", env.len()));
    Ok(env)
}

async fn run_develop_env(
    flake_dir: &Path,
    extra_args: &[String],
    log: &mut String,
) -> anyhow::Result<HashMap<String, String>> {
    let mut args = vec!["develop".to_string()];
    args.extend(extra_args.iter().cloned());
    args.push(flake_dir.display().to_string());
    args.extend(["--command".to_string(), "env".to_string(), "-0".to_string()]);
    log.push_str(&format!("$ nix {}\n", args.join(" ")));
    let output = run_command("nix", &args, flake_dir).await?;
    append_stderr(log, &output);
    if !output.status.success() {
        bail!("nix develop failed: {}", output.status);
    }
    let env = parse_env_nul(&output.stdout);
    log.push_str(&format!("captured {} environment variables\n", env.len()));
    Ok(env)
}

async fn run_shell_env(
    shell_dir: &Path,
    extra_args: &[String],
    log: &mut String,
) -> anyhow::Result<HashMap<String, String>> {
    let mut args = vec!["--run".to_string(), "env -0".to_string()];
    args.extend(extra_args.iter().cloned());
    args.push(shell_dir.display().to_string());
    log.push_str(&format!("$ nix-shell {}\n", args.join(" ")));
    let output = run_command("nix-shell", &args, shell_dir).await?;
    append_stderr(log, &output);
    if !output.status.success() {
        bail!("nix-shell failed: {}", output.status);
    }
    let env = parse_env_nul(&output.stdout);
    log.push_str(&format!("captured {} environment variables\n", env.len()));
    Ok(env)
}

async fn run_command(
    program: &str,
    args: &[String],
    current_dir: &Path,
) -> anyhow::Result<std::process::Output> {
    let program = resolve_program(program)
        .ok_or_else(|| anyhow!("{program} is not installed or was not found on PATH"))?;
    let program_display = program.display().to_string();
    let mut command = new_command(&program);
    command
        .args(args)
        .current_dir(current_dir)
        .kill_on_drop(true);
    command
        .output()
        .await
        .with_context(|| format!("running {} {}", program_display, args.join(" ")))
}

fn resolve_program(program: &str) -> Option<PathBuf> {
    if program.contains('/') {
        return Some(PathBuf::from(program));
    }

    if let Ok(path) = which::which(program) {
        return Some(path);
    }

    let candidates = [
        paths::home_dir().join(".nix-profile/bin").join(program),
        PathBuf::from("/nix/var/nix/profiles/default/bin").join(program),
        PathBuf::from("/run/current-system/sw/bin").join(program),
    ];
    candidates.into_iter().find(|path| path.is_file())
}

fn append_stderr(log: &mut String, output: &std::process::Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    log.push_str(&stderr);
    if !stderr.is_empty() && !stderr.ends_with('\n') {
        log.push('\n');
    }
}

#[derive(Deserialize)]
struct PrintDevEnv {
    variables: HashMap<String, PrintDevEnvVariable>,
}

#[derive(Deserialize)]
struct PrintDevEnvVariable {
    value: Option<String>,
}

fn parse_print_dev_env(stdout: &[u8]) -> anyhow::Result<HashMap<String, String>> {
    let output: PrintDevEnv =
        serde_json::from_slice(stdout).context("parsing nix print-dev-env JSON output")?;
    Ok(output
        .variables
        .into_iter()
        .filter_map(|(key, variable)| Some((key, variable.value?)))
        .collect())
}

fn parse_env_nul(stdout: &[u8]) -> HashMap<String, String> {
    String::from_utf8_lossy(stdout)
        .split('\0')
        .filter_map(|entry| {
            let (key, value) = entry.split_once('=')?;
            (!key.is_empty()).then(|| (key.to_string(), value.to_string()))
        })
        .collect()
}

fn merge_with_process_environment(mut env: HashMap<String, String>) -> HashMap<String, String> {
    for key in [
        "PWD",
        "OLDPWD",
        "SHLVL",
        "_",
        "TMPDIR",
        "TMP",
        "TEMP",
        "TEMPDIR",
        "NIX_BUILD_TOP",
        "PS1",
        "PS2",
        "PS4",
        "PROMPT_COMMAND",
    ] {
        env.remove(key);
    }
    env.retain(|key, _| !key.starts_with("BASH_FUNC_"));

    let mut merged: HashMap<String, String> = std::env::vars().collect();
    merged.extend(env);
    merged
}

pub struct NixEnvironmentStatus {
    workspace: WeakEntity<Workspace>,
    _store_subscription: Option<Subscription>,
}

impl NixEnvironmentStatus {
    pub fn new(workspace: &Workspace, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store_subscription = NixEnvironmentStore::try_global(cx)
            .map(|store| cx.subscribe(&store, move |_, _, _, cx| cx.notify()));

        Self {
            workspace: workspace.weak_handle(),
            _store_subscription: store_subscription,
        }
    }

    fn root(&self, cx: &App) -> Option<PathBuf> {
        self.workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .root_paths(cx)
                    .first()
                    .map(|path| path.to_path_buf())
            })
            .ok()
            .flatten()
    }

    fn dispatch_reload(&self, window: &mut Window, cx: &mut App) {
        window.dispatch_action(Box::new(ReloadNixEnvironment), cx);
    }
}

impl Render for NixEnvironmentStatus {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = ProjectSettings::get_global(cx).nix_environment.clone();
        if !settings.enabled || !settings.show_status_item || cfg!(target_os = "windows") {
            return Empty.into_any_element();
        }
        let Some(root) = self.root(cx) else {
            return Empty.into_any_element();
        };
        let Some(store) = NixEnvironmentStore::try_global(cx) else {
            return Empty.into_any_element();
        };
        let state = store.read(cx).state(&root);
        let has_config = settings.command.is_some() || {
            let directory = settings
                .flake_path
                .as_ref()
                .map(|path| root.join(path))
                .unwrap_or_else(|| root.clone());
            directory.join("flake.nix").is_file() || directory.join("shell.nix").is_file()
        };
        if !has_config && matches!(state, NixEnvironmentState::Idle) {
            return Empty.into_any_element();
        }
        let loading = matches!(state, NixEnvironmentState::Loading);
        let (icon, tooltip, opens_logs) = match &state {
            NixEnvironmentState::Idle => (
                IconName::ToolTerminal,
                "Load the Nix development environment",
                false,
            ),
            NixEnvironmentState::Loading => (
                IconName::ToolTerminal,
                "Loading the Nix development environment. Click to view logs.",
                true,
            ),
            NixEnvironmentState::Ready(_) => (
                IconName::Check,
                "Nix development environment is active. Click to reload.",
                false,
            ),
            NixEnvironmentState::Failed(_) => (
                IconName::Warning,
                "Failed to load the Nix development environment. Click to view logs.",
                true,
            ),
            NixEnvironmentState::Deactivated => (
                IconName::ToolTerminal,
                "Nix development environment is inactive. Click to load it.",
                false,
            ),
        };

        let button = Button::new("nix-environment-status", "Nix")
            .label_size(LabelSize::Small)
            .start_icon(Icon::new(icon).size(IconSize::Small))
            .loading(loading)
            .tooltip(Tooltip::text(tooltip))
            .on_click(cx.listener(move |this, _, window, cx| {
                if opens_logs {
                    window.dispatch_action(Box::new(OpenNixEnvironmentLogs), cx);
                } else {
                    this.dispatch_reload(window, cx);
                }
            }));

        right_click_menu("nix-environment-status-menu")
            .trigger(move |_is_active, _window, _cx| button)
            .menu(move |window, cx| {
                let loading = matches!(
                    store.read_with(cx, |store, _| store.state(&root)),
                    NixEnvironmentState::Loading
                );
                ContextMenu::build(window, cx, move |menu, _window, _cx| {
                    let menu = if loading {
                        menu.entry("Cancel reload", None, |window, cx| {
                            window.dispatch_action(Box::new(CancelNixEnvironmentReload), cx);
                        })
                    } else {
                        menu.entry("Reload Nix", None, |window, cx| {
                            window.dispatch_action(Box::new(ReloadNixEnvironment), cx);
                        })
                    };
                    menu.entry("Show logs", None, |window, cx| {
                        window.dispatch_action(Box::new(OpenNixEnvironmentLogs), cx);
                    })
                })
            })
            .into_any_element()
    }
}

impl EventEmitter<()> for NixEnvironmentStatus {}

impl StatusItemView for NixEnvironmentStatus {
    fn set_active_pane_item(
        &mut self,
        _: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.notify();
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        Some(HideStatusItem::new(|settings| {
            settings
                .project
                .nix_environment
                .get_or_insert_default()
                .show_status_item = Some(false);
        }))
    }
}

pub struct NixEnvironmentLogView {
    editor: Entity<Editor>,
    root: PathBuf,
    _store_subscription: Subscription,
}

impl NixEnvironmentLogView {
    pub fn new(
        store: Entity<NixEnvironmentStore>,
        root: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_logs = store.read(cx).logs(&root);
        let editor = cx.new(|cx| {
            let mut editor = Editor::multi_line(window, cx);
            editor.set_text(initial_logs, window, cx);
            editor.set_read_only(true);
            editor
        });
        let store_subscription = cx.subscribe_in(&store, window, {
            let root = root.clone();
            move |this, store, event, window, cx| {
                let event_root = match event {
                    NixEnvironmentEvent::StateChanged { root } => root,
                    NixEnvironmentEvent::LogsChanged { root } => root,
                };
                if event_root != &root {
                    return;
                }
                let logs = store.read(cx).logs(&root);
                this.editor.update(cx, |editor, cx| {
                    editor.set_text(logs, window, cx);
                    editor.set_read_only(true);
                    editor.move_to_end(&MoveToEnd, window, cx);
                });
            }
        });

        Self {
            editor,
            root,
            _store_subscription: store_subscription,
        }
    }
}

impl EventEmitter<EditorEvent> for NixEnvironmentLogView {}

impl Focusable for NixEnvironmentLogView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Render for NixEnvironmentLogView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.editor.clone())
    }
}

impl Item for NixEnvironmentLogView {
    type Event = EditorEvent;

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(workspace::item::ItemEvent)) {
        Editor::to_item_events(event, f)
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        "Nix Environment Logs".into()
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::ToolTerminal))
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        _workspace_id: Option<workspace::WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>>
    where
        Self: Sized,
    {
        let store = NixEnvironmentStore::global(cx);
        let root = self.root.clone();
        Task::ready(Some(cx.new(|cx| Self::new(store, root, window, cx))))
    }

    fn is_dirty(&self, _: &App) -> bool {
        false
    }
}

pub fn init(cx: &mut App) {
    let store = cx.new(|_| NixEnvironmentStore::default());
    cx.set_global(GlobalNixEnvironmentStore(store));

    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else {
            return;
        };

        workspace
            .register_action(|workspace, _: &ReloadNixEnvironment, window, cx| {
                reload_workspace(workspace, window, cx);
            })
            .register_action(|workspace, _: &CancelNixEnvironmentReload, _window, cx| {
                cancel_reload_workspace(workspace, cx);
            })
            .register_action(|workspace, _: &OpenNixEnvironmentLogs, window, cx| {
                open_logs(workspace, window, cx);
            })
            .register_action(|workspace, _: &DeactivateNixEnvironment, window, cx| {
                deactivate_workspace(workspace, window, cx);
            });

        auto_activate(workspace, window, cx);
    })
    .detach();
}

fn reload_workspace(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(root) = workspace
        .root_paths(cx)
        .first()
        .map(|path| path.to_path_buf())
    else {
        return;
    };
    let Some(store) = NixEnvironmentStore::try_global(cx) else {
        return;
    };
    if !ProjectSettings::get_global(cx).nix_environment.enabled || cfg!(target_os = "windows") {
        return;
    }

    cx.spawn_in(window, async move |workspace, cx| {
        let result = store
            .update(cx, |store, cx| store.load(root.clone(), cx))
            .await;
        match result {
            NixEnvironmentLoadResult::Loaded(env) => {
                workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.reload_with_environment(Some(env), window, cx)
                    })?
                    .await?;
            }
            NixEnvironmentLoadResult::Failed => {
                let message = store.read_with(cx, |store, _| match store.state(&root) {
                    NixEnvironmentState::Failed(message) => message,
                    _ => "Nix environment failed to load".to_string(),
                });
                workspace.update_in(cx, |workspace, _, cx| {
                    show_failure_notification(workspace, root.clone(), &message, cx);
                })?;
            }
            NixEnvironmentLoadResult::Cancelled => {}
        }
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

fn cancel_reload_workspace(workspace: &mut Workspace, cx: &mut Context<Workspace>) {
    let Some(root) = workspace
        .root_paths(cx)
        .first()
        .map(|path| path.to_path_buf())
    else {
        return;
    };
    let Some(store) = NixEnvironmentStore::try_global(cx) else {
        return;
    };
    store.update(cx, |store, cx| store.cancel_load(root, cx));
}

fn deactivate_workspace(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(root) = workspace
        .root_paths(cx)
        .first()
        .map(|path| path.to_path_buf())
    else {
        return;
    };
    let Some(store) = NixEnvironmentStore::try_global(cx) else {
        return;
    };

    let was_ready = matches!(store.read(cx).state(&root), NixEnvironmentState::Ready(_));
    store.update(cx, |store, cx| store.deactivate(root, cx));
    if !was_ready {
        return;
    }
    cx.spawn_in(window, async move |workspace, cx| {
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.reload_with_environment(None, window, cx)
            })?
            .await?;
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

fn open_logs(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(root) = workspace
        .root_paths(cx)
        .first()
        .map(|path| path.to_path_buf())
    else {
        return;
    };
    let Some(store) = NixEnvironmentStore::try_global(cx) else {
        return;
    };

    let log_view = if let Some(log_view) = workspace.item_of_type::<NixEnvironmentLogView>(cx) {
        log_view
    } else {
        let log_view = cx.new(|cx| NixEnvironmentLogView::new(store, root, window, cx));
        match workspace.find_pane_in_direction(SplitDirection::Right, cx) {
            Some(pane) => {
                workspace.add_item(
                    pane,
                    Box::new(log_view.clone()),
                    None,
                    true,
                    true,
                    window,
                    cx,
                );
            }
            None => {
                workspace.split_item(
                    SplitDirection::Right,
                    Box::new(log_view.clone()),
                    window,
                    cx,
                );
            }
        }
        log_view
    };

    log_view.update(cx, |log_view, cx| {
        window.focus(&log_view.focus_handle(cx), cx);
    });
}

fn auto_activate(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let settings = ProjectSettings::get_global(cx).nix_environment.clone();
    if !settings.enabled || !settings.auto_activate || cfg!(target_os = "windows") {
        return;
    }

    let project = workspace.project().clone();
    if !project.read(cx).is_local() || project.read(cx).cli_environment(cx).is_some() {
        return;
    }
    let Some(store) = NixEnvironmentStore::try_global(cx) else {
        return;
    };

    let fs = <dyn Fs>::global(cx).clone();
    cx.spawn_in(window, async move |workspace, cx| {
        let scans_complete =
            workspace.update(cx, |workspace, cx| workspace.worktree_scans_complete(cx))?;
        scans_complete.await;

        let root = workspace.update(cx, |workspace, cx| {
            workspace
                .root_paths(cx)
                .first()
                .map(|path| path.to_path_buf())
        })?;
        let Some(root) = root else {
            return anyhow::Ok(());
        };
        if workspace.update(cx, |workspace, _| workspace.is_restoring())? {
            return anyhow::Ok(());
        }
        if !matches!(
            store.read_with(cx, |store, _| store.state(&root)),
            NixEnvironmentState::Idle
        ) {
            return anyhow::Ok(());
        }

        if !has_nix_config(&root, &settings, fs.as_ref()).await {
            return anyhow::Ok(());
        }

        let result = store
            .update(cx, |store, cx| store.load(root.clone(), cx))
            .await;
        let env = match result {
            NixEnvironmentLoadResult::Loaded(env) => env,
            NixEnvironmentLoadResult::Failed => {
                let message = store.read_with(cx, |store, _| match store.state(&root) {
                    NixEnvironmentState::Failed(message) => message,
                    _ => "Nix environment failed to load".to_string(),
                });
                workspace.update_in(cx, |workspace, _, cx| {
                    show_failure_notification(workspace, root.clone(), &message, cx);
                })?;
                return anyhow::Ok(());
            }
            NixEnvironmentLoadResult::Cancelled => return anyhow::Ok(()),
        };
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.reload_with_environment(Some(env), window, cx)
            })?
            .await?;
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

async fn has_nix_config(root: &Path, settings: &NixEnvironmentSettings, fs: &dyn Fs) -> bool {
    if settings.command.is_some() {
        return true;
    }
    let directory = settings
        .flake_path
        .as_ref()
        .map(|path| root.join(path))
        .unwrap_or_else(|| root.to_path_buf());
    fs.is_file(&directory.join("flake.nix")).await || fs.is_file(&directory.join("shell.nix")).await
}

fn show_failure_notification(
    workspace: &mut Workspace,
    root: PathBuf,
    error: &str,
    cx: &mut Context<Workspace>,
) {
    struct NixEnvironmentFailure;
    let notification_id = NotificationId::composite::<NixEnvironmentFailure>(SharedString::from(
        root.display().to_string(),
    ));
    let message = format!("Failed to load the Nix environment: {error}");
    workspace.show_notification(notification_id, cx, |cx| {
        cx.new(move |cx| {
            MessageNotification::new_from_builder(cx, move |_window, _cx| {
                div()
                    .id("nix-environment-failure-message")
                    .child(Label::new(message.clone()))
                    .into_any_element()
            })
            .primary_message("Show Logs")
            .primary_icon(IconName::Warning)
            .primary_on_click(|window, cx| {
                window.dispatch_action(Box::new(OpenNixEnvironmentLogs), cx);
            })
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nul_separated_environment() {
        let env = parse_env_nul(b"PATH=/nix/store/bin:/usr/bin\0HOME=/home/user\0EMPTY=\0");

        assert_eq!(
            env.get("PATH"),
            Some(&"/nix/store/bin:/usr/bin".to_string())
        );
        assert_eq!(env.get("HOME"), Some(&"/home/user".to_string()));
        assert_eq!(env.get("EMPTY"), Some(&String::new()));
    }

    #[test]
    fn parses_print_dev_env_json() {
        let json = br#"{
            "variables": {
                "PATH": { "type": "exported", "value": "/nix/store/bin:/usr/bin" },
                "UNSET": { "type": "exported" }
            }
        }"#;

        let env = parse_print_dev_env(json).expect("valid print-dev-env output");

        assert_eq!(
            env.get("PATH"),
            Some(&"/nix/store/bin:/usr/bin".to_string())
        );
        assert!(!env.contains_key("UNSET"));
    }

    #[test]
    fn rejects_invalid_print_dev_env_json() {
        assert!(parse_print_dev_env(b"not json").is_err());
    }

    #[test]
    fn sanitizes_nix_build_variables() {
        let mut flake_env = HashMap::default();
        flake_env.insert("PATH".to_string(), "/nix/store/bin".to_string());
        flake_env.insert("TMPDIR".to_string(), "/tmp/nix-shell-123".to_string());
        flake_env.insert("NIX_BUILD_TOP".to_string(), "/build".to_string());
        flake_env.insert("PWD".to_string(), "/build".to_string());
        flake_env.insert("BASH_FUNC_foo%%".to_string(), "() { :; }".to_string());
        flake_env.insert("IN_NIX_SHELL".to_string(), "impure".to_string());

        let merged = merge_with_process_environment(flake_env);

        assert_eq!(merged.get("PATH"), Some(&"/nix/store/bin".to_string()));
        assert_eq!(merged.get("IN_NIX_SHELL"), Some(&"impure".to_string()));
        assert_ne!(
            merged.get("TMPDIR"),
            Some(&"/tmp/nix-shell-123".to_string())
        );
        assert_ne!(merged.get("NIX_BUILD_TOP"), Some(&"/build".to_string()));
        assert_ne!(merged.get("PWD"), Some(&"/build".to_string()));
        assert!(!merged.contains_key("BASH_FUNC_foo%%"));
    }

    #[test]
    fn preserves_process_environment_values() {
        let merged = merge_with_process_environment(HashMap::default());

        assert_eq!(merged.get("PATH"), std::env::var("PATH").ok().as_ref());
    }

    #[test]
    fn log_buffer_truncates_oldest_lines() {
        let mut buffer = LogBuffer::default();
        for index in 0..MAX_LOG_LINES + 5 {
            buffer.push(&format!("line {index}"));
        }

        assert!(buffer.truncated);
        assert_eq!(buffer.lines.len(), MAX_LOG_LINES);
        assert_eq!(buffer.lines.front().map(String::as_str), Some("line 5"));
        assert!(
            buffer
                .text()
                .starts_with("... earlier log lines were truncated ...\n")
        );
    }
}

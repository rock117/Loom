use gpui::prelude::*;
use gpui::*;

use crate::model::{
    ConnectionState, ProfileKind, export_workspace_to, import_workspace_from,
};
use crate::shared::actions::*;
use crate::shared::theme;
use crate::session::known_hosts::{self, HostKeyMismatch};
use crate::ui::app_bus::{AppBus, AppBusEvent};
use crate::ui::context_panel::{ContextPanel, ContextPanelEvent};
use crate::ui::docker_picker::{DockerPicker, DockerPickerEvent};
use crate::ui::host_key_prompt::{HostKeyPrompt, HostKeyPromptEvent};
use crate::ui::local_form::{LocalForm, LocalFormEvent};
use crate::ui::password_prompt::{PasswordPrompt, PasswordPromptEvent, SshPasswordRole};
use crate::ui::persistence::Persistence;
use crate::ui::settings::{SettingsEvent, SettingsPanel};
use crate::ui::sidebar::{Sidebar, SidebarEvent};
use crate::ui::ssh_form::{SshForm, SshFormEvent};
use crate::ui::status_bar::{StatusBar, StatusBarEvent};
use crate::ui::tab_bar::{TabBar, TabBarEvent};
use crate::ui::pane_layout::SplitDirection;
use crate::ui::tab_manager::{SessionOpResult, TabManager};
use crate::ui::terminal_pane::TerminalPane;
use crate::ui::workspace_store::{Selection, WorkspaceStore};
use crate::ui::wsl_form::{WslForm, WslFormEvent};

struct ContextResizeDrag {
    start_x: f32,
    start_width: f32,
}

/// After password modal submit — what to run (keyring may also store the password).
#[derive(Clone, Debug)]
enum PendingPasswordAction {
    /// Open a Bound SSH profile (default when unset historically).
    Open,
    ReconnectTab(uuid::Uuid),
    ReconnectPane(uuid::Uuid),
    DuplicateTab,
    SplitPane {
        pane_id: uuid::Uuid,
        direction: SplitDirection,
    },
    /// Docker picker: list containers on an SSH host after password entry.
    DockerList {
        profile_id: uuid::Uuid,
    },
}

pub struct WorkspaceView {
    focus_handle: FocusHandle,
    store: Entity<WorkspaceStore>,
    app_bus: Entity<AppBus>,
    persistence: Entity<Persistence>,
    tabs: Entity<TabManager>,
    sidebar: Entity<Sidebar>,
    tab_bar: Entity<TabBar>,
    terminal_pane: Entity<TerminalPane>,
    context_panel: Entity<ContextPanel>,
    status_bar: Entity<StatusBar>,
    settings: Entity<SettingsPanel>,
    ssh_form: Entity<SshForm>,
    wsl_form: Entity<WslForm>,
    docker_picker: Entity<DockerPicker>,
    local_form: Entity<LocalForm>,
    password_prompt: Option<Entity<PasswordPrompt>>,
    host_key_prompt: Option<Entity<HostKeyPrompt>>,
    pending_password: Option<PendingPasswordAction>,
    /// Oneshot passwords collected across sequential jump/target prompts (not keyring).
    password_oneshot_target: Option<String>,
    password_oneshot_jump: Option<String>,
    sidebar_width: f32,
    sidebar_visible: bool,
    resizing_sidebar: bool,
    context_panel_width: f32,
    context_panel_visible: bool,
    context_resize: Option<ContextResizeDrag>,
    show_settings: bool,
    show_ssh_form: bool,
    show_wsl_form: bool,
    show_docker_picker: bool,
    show_local_form: bool,
    /// Tab waiting for Save As… dialog to create a profile, then bind.
    pending_save_as_tab: Option<uuid::Uuid>,
    restore_tabs: Vec<(uuid::Uuid, Option<String>)>,
    _subscriptions: Vec<Subscription>,
}

impl WorkspaceView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = cx.new(WorkspaceStore::load);
        let font_size = store.read(cx).ui_state.font_size.max(
            store.read(cx).settings.font_size,
        );
        let sidebar_width = store.read(cx).ui_state.sidebar_width.max(0.0);
        let sidebar_visible = store.read(cx).ui_state.sidebar_visible;
        let context_panel_width = store.read(cx).ui_state.context_panel_width.max(0.0);
        let context_panel_visible = store.read(cx).ui_state.context_panel_visible;
        let restore_tabs: Vec<(uuid::Uuid, Option<String>)> = store
            .read(cx)
            .ui_state
            .open_tabs
            .iter()
            .filter_map(|t| {
                let id = t.profile_id;
                let title = t.title.clone();
                store
                    .read(cx)
                    .workspace
                    .find_profile(id)
                    .filter(|p| p.kind.visible_in_sidebar())
                    .map(|p| (p.id, title))
            })
            .collect();

        let show_line_numbers = store.read(cx).settings.show_line_numbers;
        let show_line_times = store.read(cx).settings.show_line_times;
        let ansi_palette = store.read(cx).settings.ansi_palette;
        let app_bus = cx.new(|_| AppBus);
        let tabs = cx.new(|_cx| {
            TabManager::new(
                font_size,
                show_line_numbers,
                show_line_times,
                ansi_palette,
                app_bus.clone(),
            )
        });
        let sidebar = cx.new(|cx| Sidebar::new(store.clone(), cx));
        let tab_bar = cx.new(|cx| TabBar::new(tabs.clone(), store.clone(), cx));
        let terminal_pane = cx.new(|cx| TerminalPane::new(tabs.clone(), store.clone(), cx));
        let context_panel = cx.new(|cx| ContextPanel::new(store.clone(), tabs.clone(), cx));
        let status_bar = cx.new(|cx| StatusBar::new(store.clone(), tabs.clone(), cx));
        let settings = cx.new(|cx| SettingsPanel::new(store.clone(), cx));
        let ssh_form = cx.new(|cx| SshForm::new(store.clone(), cx));
        let wsl_form = cx.new(|cx| WslForm::new(store.clone(), cx));
        let docker_picker = cx.new(|cx| DockerPicker::new(store.clone(), cx));
        let local_form = cx.new(|cx| LocalForm::new(store.clone(), cx));
        let workspace_weak = cx.weak_entity();
        let persistence = cx.new(|cx| {
            Persistence::new(app_bus.clone(), store.clone(), workspace_weak, cx)
        });

        // Close: flush without process_cwd, then allow DestroyWindow (avoid return-false limbo).
        // Ctrl+Q still uses WillQuit → flush_for_quit + cx.quit().
        let persistence_for_close = persistence.clone();
        window.on_window_should_close(cx, move |_window, cx| {
            if !persistence_for_close.read(cx).allow_window_close() {
                persistence_for_close.update(cx, |p, cx| p.prepare_window_close(cx));
            }
            true
        });

        let mut view = Self {
            focus_handle: cx.focus_handle(),
            store: store.clone(),
            app_bus: app_bus.clone(),
            persistence: persistence.clone(),
            tabs: tabs.clone(),
            sidebar: sidebar.clone(),
            tab_bar: tab_bar.clone(),
            terminal_pane: terminal_pane.clone(),
            context_panel: context_panel.clone(),
            status_bar: status_bar.clone(),
            settings: settings.clone(),
            ssh_form: ssh_form.clone(),
            wsl_form: wsl_form.clone(),
            docker_picker: docker_picker.clone(),
            local_form: local_form.clone(),
            password_prompt: None,
            host_key_prompt: None,
            pending_password: None,
            password_oneshot_target: None,
            password_oneshot_jump: None,
            sidebar_width,
            sidebar_visible,
            resizing_sidebar: false,
            context_panel_width,
            context_panel_visible,
            context_resize: None,
            show_settings: false,
            show_ssh_form: false,
            show_wsl_form: false,
            show_docker_picker: false,
            show_local_form: false,
            pending_save_as_tab: None,
            restore_tabs,
            _subscriptions: Vec::new(),
        };

        view._subscriptions.push(cx.observe(&tabs, |this, _tabs, cx| {
            this.maybe_auto_show_files_for_ssh(cx);
            this.sync_sidebar_to_active_pane(cx);
        }));

        view._subscriptions.push(cx.subscribe_in(
            &app_bus,
            window,
            |this, _, event, window, cx| match event {
                AppBusEvent::SplitPane { pane_id, direction } => {
                    let pane_id = *pane_id;
                    let direction = *direction;
                    this.request_split_pane(pane_id, direction, window, cx);
                }
                AppBusEvent::ReconnectPane { pane_id } => {
                    let pane_id = *pane_id;
                    this.request_reconnect_pane(pane_id, window, cx);
                }
                AppBusEvent::DuplicateActiveTab => {
                    this.request_duplicate_tab(window, cx);
                }
                AppBusEvent::HostKeyChanged { pane_id, mismatch } => {
                    let pane_id = *pane_id;
                    let mismatch = mismatch.clone();
                    this.show_host_key_prompt(pane_id, mismatch, window, cx);
                }
                AppBusEvent::Toast(msg) => {
                    this.set_toast(msg.clone(), cx);
                }
                AppBusEvent::WorkingDirectoryChanged { pane_id, path } => {
                    let pane_id = *pane_id;
                    let path = path.clone();
                    this.context_panel.update(cx, |panel, cx| {
                        panel.on_pane_cwd_changed(pane_id, path, cx);
                    });
                }
                _ => {}
            },
        ));

        view._subscriptions.push(cx.subscribe_in(
            &sidebar,
            window,
            |this, _, event, window, cx| match event {
                SidebarEvent::OpenProfile(id) => this.open_profile_id(*id, window, cx),
                SidebarEvent::ShowProfileMenu(_) => {}
                SidebarEvent::OpenSettings => {
                    this.show_settings = true;
                    this.show_ssh_form = false;
                    this.show_wsl_form = false;
                    this.show_docker_picker = false;
                    this.show_local_form = false;
                    this.password_prompt = None;
                    cx.notify();
                }
                SidebarEvent::OpenSshForm => {
                    this.ssh_form.update(cx, |f, cx| f.reset(cx));
                    this.show_ssh_form = true;
                    this.show_wsl_form = false;
                    this.show_docker_picker = false;
                    this.show_local_form = false;
                    this.show_settings = false;
                    this.password_prompt = None;
                    cx.notify();
                    cx.defer_in(window, |this, window, cx| {
                        this.ssh_form.read(cx).focus(window);
                    });
                }
                SidebarEvent::OpenWslForm => {
                    this.wsl_form.update(cx, |f, cx| f.reset(cx));
                    this.show_wsl_form = true;
                    this.show_ssh_form = false;
                    this.show_docker_picker = false;
                    this.show_local_form = false;
                    this.show_settings = false;
                    this.password_prompt = None;
                    cx.notify();
                    cx.defer_in(window, |this, window, cx| {
                        this.wsl_form.read(cx).focus(window);
                    });
                }
                SidebarEvent::OpenDockerPicker => {
                    this.docker_picker.update(cx, |f, cx| f.reset(cx));
                    this.show_docker_picker = true;
                    this.show_ssh_form = false;
                    this.show_wsl_form = false;
                    this.show_local_form = false;
                    this.show_settings = false;
                    this.password_prompt = None;
                    cx.notify();
                    cx.defer_in(window, |this, window, cx| {
                        this.docker_picker.read(cx).focus(window);
                    });
                }
                SidebarEvent::EditSshProfile(id) => {
                    let id = *id;
                    this.ssh_form.update(cx, |f, cx| f.load_for_edit(id, cx));
                    this.show_ssh_form = true;
                    this.show_wsl_form = false;
                    this.show_docker_picker = false;
                    this.show_local_form = false;
                    this.show_settings = false;
                    this.password_prompt = None;
                    cx.notify();
                    cx.defer_in(window, |this, window, cx| {
                        this.ssh_form.read(cx).focus(window);
                    });
                }
                SidebarEvent::EditLocalProfile(id) => {
                    this.open_local_form(*id, window, cx);
                }
            },
        ));

        view._subscriptions.push(cx.subscribe_in(
            &ssh_form,
            window,
            move |this, _, event: &SshFormEvent, window, cx| match event {
                SshFormEvent::Close => {
                    this.show_ssh_form = false;
                    this.pending_save_as_tab = None;
                    cx.notify();
                }
                SshFormEvent::Saved {
                    profile_id,
                    connect,
                    oneshot_password,
                    oneshot_jump_password,
                } => {
                    this.show_ssh_form = false;
                    if this.finish_pending_save_as(*profile_id, cx) {
                        // Bound current session; do not open a second tab.
                    } else if *connect {
                        this.connect_ssh(
                            *profile_id,
                            oneshot_password.clone(),
                            oneshot_jump_password.clone(),
                            window,
                            cx,
                        );
                    } else {
                        this.set_toast("Saved successfully", cx);
                    }
                    cx.notify();
                }
                SshFormEvent::Toast(msg) => {
                    this.set_toast(msg.clone(), cx);
                }
            },
        ));

        view._subscriptions.push(cx.subscribe_in(
            &wsl_form,
            window,
            move |this, _, event: &WslFormEvent, window, cx| match event {
                WslFormEvent::Close => {
                    this.show_wsl_form = false;
                    this.show_docker_picker = false;
                    cx.notify();
                }
                WslFormEvent::Saved {
                    profile_id,
                    connect,
                } => {
                    this.show_wsl_form = false;
                    this.show_docker_picker = false;
                    if *connect {
                        this.open_profile_id(*profile_id, window, cx);
                    } else {
                        this.set_toast("Saved successfully", cx);
                    }
                    cx.notify();
                }
            },
        ));

        view._subscriptions.push(cx.subscribe_in(
            &docker_picker,
            window,
            move |this, _, event: &DockerPickerEvent, window, cx| match event {
                DockerPickerEvent::Close => {
                    this.show_docker_picker = false;
                    cx.notify();
                }
                DockerPickerEvent::Saved {
                    profile_id,
                    connect,
                } => {
                    this.show_docker_picker = false;
                    if *connect {
                        this.open_profile_id(*profile_id, window, cx);
                    } else {
                        this.set_toast("Saved successfully", cx);
                    }
                    cx.notify();
                }
                DockerPickerEvent::NeedSshPassword { profile_id } => {
                    let title = this
                        .store
                        .read(cx)
                        .workspace
                        .find_profile(*profile_id)
                        .map(|p| p.name.clone())
                        .unwrap_or_else(|| "SSH".into());
                    this.show_password_prompt(
                        *profile_id,
                        title,
                        SshPasswordRole::Target,
                        PendingPasswordAction::DockerList {
                            profile_id: *profile_id,
                        },
                        window,
                        cx,
                    );
                }
            },
        ));

        view._subscriptions.push(cx.subscribe_in(
            &local_form,
            window,
            move |this, _, event: &LocalFormEvent, _window, cx| match event {
                LocalFormEvent::Close => {
                    this.show_local_form = false;
                    this.pending_save_as_tab = None;
                    cx.notify();
                }
                LocalFormEvent::Saved { profile_id } => {
                    this.show_local_form = false;
                    if !this.finish_pending_save_as(*profile_id, cx) {
                        this.set_toast("Saved successfully", cx);
                    }
                    cx.notify();
                }
            },
        ));

        view._subscriptions.push(cx.subscribe_in(
            &tab_bar,
            window,
            |this, _, event, window, cx| match event {
                TabBarEvent::NewTab => this.new_local_tab(window, cx),
                TabBarEvent::Changed => this.persist_tabs(cx),
                TabBarEvent::Split(direction) => {
                    let direction = *direction;
                    let focused = this.tabs.read(cx).active_tab().map(|t| t.focused);
                    if let Some(pane_id) = focused {
                        this.request_split_pane(pane_id, direction, window, cx);
                    }
                }
                TabBarEvent::DuplicateTab => {
                    this.request_duplicate_tab(window, cx);
                }
                TabBarEvent::SaveAs { tab_id } => {
                    this.begin_save_as(*tab_id, window, cx);
                }
                TabBarEvent::SaveCwdToProfile { tab_id } => {
                    this.save_cwd_to_profile(*tab_id, cx);
                }
            },
        ));

        view._subscriptions.push(cx.subscribe_in(
            &status_bar,
            window,
            |this, _, event, window, cx| match event {
                StatusBarEvent::Reconnect(id) => {
                    let tab_id = *id;
                    this.request_reconnect_tab(tab_id, window, cx);
                }
                StatusBarEvent::OpenSettings => {
                    this.show_settings = true;
                    this.show_ssh_form = false;
                    this.show_wsl_form = false;
                    this.show_docker_picker = false;
                    this.show_local_form = false;
                    this.password_prompt = None;
                    cx.notify();
                }
                StatusBarEvent::EditSshProfile(id) => {
                    let id = *id;
                    this.ssh_form.update(cx, |f, cx| f.load_for_edit(id, cx));
                    this.show_ssh_form = true;
                    this.show_wsl_form = false;
                    this.show_docker_picker = false;
                    this.show_local_form = false;
                    this.show_settings = false;
                    this.password_prompt = None;
                    cx.notify();
                    cx.defer_in(window, |this, window, cx| {
                        this.ssh_form.read(cx).focus(window);
                    });
                }
                StatusBarEvent::EditLocalProfile(id) => {
                    this.open_local_form(*id, window, cx);
                }
                StatusBarEvent::ToggleSidebar => {
                    this.toggle_sidebar(window, cx);
                }
                StatusBarEvent::ToggleContextPanel => {
                    this.toggle_context_panel(cx);
                }
                StatusBarEvent::FocusPortForwards => {
                    if !this.context_panel_visible {
                        this.context_panel_visible = true;
                        this.store.update(cx, |s, _| {
                            s.ui_state.context_panel_visible = true;
                        });
                    }
                    this.context_panel.update(cx, |panel, cx| {
                        panel.focus_port_forwards(cx);
                    });
                    cx.notify();
                }
            },
        ));

        view._subscriptions.push(cx.subscribe_in(
            &context_panel,
            window,
            |this, _, event, window, cx| match event {
                ContextPanelEvent::Toast(msg) => {
                    this.set_toast(msg.clone(), cx);
                }
                ContextPanelEvent::ReconnectPane(pane_id) => {
                    this.request_reconnect_pane(*pane_id, window, cx);
                }
            },
        ));

        view._subscriptions.push(cx.subscribe_in(
            &settings,
            window,
            |this, _, event, _window, cx| match event {
                SettingsEvent::Close => {
                    this.show_settings = false;
                    cx.notify();
                }
                SettingsEvent::Export => this.export_workspace(cx),
                SettingsEvent::Import => this.import_workspace(cx),
                SettingsEvent::FontSizeChanged(size) => {
                    this.tabs.update(cx, |m, cx| m.set_font_size(*size, cx));
                    this.persist_tabs(cx);
                }
                SettingsEvent::LineNumbersChanged(enabled) => {
                    this.tabs
                        .update(cx, |m, cx| m.set_show_line_numbers(*enabled, cx));
                }
                SettingsEvent::LineTimesChanged(enabled) => {
                    this.tabs
                        .update(cx, |m, cx| m.set_show_line_times(*enabled, cx));
                }
                SettingsEvent::AnsiPaletteChanged(palette) => {
                    this.tabs
                        .update(cx, |m, cx| m.set_ansi_palette(*palette, cx));
                }
            },
        ));

        let to_restore = view.restore_tabs.clone();
        view.restore_tabs.clear();
        cx.defer_in(window, move |this, window, cx| {
            for (pid, custom_title) in to_restore {
                this.open_profile_id(pid, window, cx);
                if let Some(title) = custom_title.filter(|t| !t.trim().is_empty()) {
                    this.tabs.update(cx, |m, cx| {
                        if let Some(tab_id) = m.active {
                            // Prefer persisted tab title over profile name.
                            m.rename_tab(tab_id, title, cx);
                        }
                    });
                }
            }
        });

        view
    }

    fn open_profile_id(&mut self, id: uuid::Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let (profile, default_shell, font_family) = {
            let s = self.store.read(cx);
            (
                s.workspace.find_profile(id).cloned(),
                s.settings.default_shell.clone(),
                s.settings.font_family.clone(),
            )
        };
        let Some(profile) = profile else {
            return;
        };

        if !profile.kind.visible_in_sidebar() {
            // WSL profiles are Windows-only; ignore open / restore on other OSes.
            return;
        }

        if let Some(role) = TabManager::ssh_password_need(&profile, false, false) {
            self.password_oneshot_target = None;
            self.password_oneshot_jump = None;
            self.show_password_prompt(
                profile.id,
                Self::password_prompt_title(&profile, role),
                role,
                PendingPasswordAction::Open,
                window,
                cx,
            );
            return;
        }

        let store = self.store.clone();
        self.tabs.update(cx, |m, cx| {
            m.open_profile(
                &profile,
                default_shell.as_deref(),
                &font_family,
                &store,
                window,
                cx,
            );
        });
        self.persist_tabs(cx);
    }

    fn connect_ssh(
        &mut self,
        profile_id: uuid::Uuid,
        oneshot_password: Option<String>,
        oneshot_jump_password: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (profile, font_family) = {
            let s = self.store.read(cx);
            (
                s.workspace.find_profile(profile_id).cloned(),
                s.settings.font_family.clone(),
            )
        };
        let Some(profile) = profile else {
            return;
        };

        self.password_oneshot_target = oneshot_password;
        self.password_oneshot_jump = oneshot_jump_password;

        if let Some(role) = TabManager::ssh_password_need(
            &profile,
            self.password_oneshot_jump.is_some(),
            self.password_oneshot_target.is_some(),
        ) {
            self.show_password_prompt(
                profile.id,
                Self::password_prompt_title(&profile, role),
                role,
                PendingPasswordAction::Open,
                window,
                cx,
            );
            return;
        }

        let target = self.password_oneshot_target.take();
        let jump = self.password_oneshot_jump.take();
        self.tabs.update(cx, |m, cx| {
            m.open_ssh_with_overrides(&profile, target, jump, &font_family, cx);
        });
        self.persist_tabs(cx);
    }

    fn password_prompt_title(profile: &crate::model::Profile, role: SshPasswordRole) -> String {
        let crate::model::ProfileKind::Ssh {
            host,
            port,
            user,
            jump,
            ..
        } = &profile.kind
        else {
            return profile.name.clone();
        };
        match role {
            SshPasswordRole::Target => {
                format!("Target · {user}@{host}:{port}")
            }
            SshPasswordRole::Jump => {
                if let Some(j) = jump {
                    format!("Jump · {}@{}:{}", j.user, j.host, j.port)
                } else {
                    format!("Jump host · {}", profile.name)
                }
            }
        }
    }

    fn show_password_prompt(
        &mut self,
        profile_id: uuid::Uuid,
        title: String,
        role: SshPasswordRole,
        action: PendingPasswordAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.host_key_prompt = None;
        let keep_docker_picker =
            matches!(&action, PendingPasswordAction::DockerList { .. });
        self.pending_password.replace(action);
        let prompt = cx.new(|cx| PasswordPrompt::new(profile_id, title, role, cx));
        self._subscriptions.push(cx.subscribe_in(&prompt, window, {
            move |this, _, event: &PasswordPromptEvent, window, cx| match event {
                PasswordPromptEvent::Cancel => {
                    this.password_prompt = None;
                    this.pending_password = None;
                    this.password_oneshot_target = None;
                    this.password_oneshot_jump = None;
                    cx.notify();
                }
                PasswordPromptEvent::Submit {
                    profile_id,
                    password,
                    role,
                    remembered,
                } => {
                    this.password_prompt = None;
                    if *remembered {
                        this.store.update(cx, |s, cx| {
                            s.mark_ssh_password_remembered(
                                *profile_id,
                                matches!(role, SshPasswordRole::Jump),
                                cx,
                            );
                        });
                    }
                    match role {
                        SshPasswordRole::Target => {
                            this.password_oneshot_target = Some(password.clone());
                        }
                        SshPasswordRole::Jump => {
                            this.password_oneshot_jump = Some(password.clone());
                        }
                    }
                    let action = this
                        .pending_password
                        .clone()
                        .unwrap_or(PendingPasswordAction::Open);
                    // Sequential: jump then target if both missing.
                    let profile = this
                        .store
                        .read(cx)
                        .workspace
                        .find_profile(*profile_id)
                        .cloned();
                    if let Some(profile) = profile.as_ref() {
                        if let Some(next) = TabManager::ssh_password_need(
                            profile,
                            this.password_oneshot_jump.is_some(),
                            this.password_oneshot_target.is_some(),
                        ) {
                            this.show_password_prompt(
                                *profile_id,
                                Self::password_prompt_title(profile, next),
                                next,
                                action,
                                window,
                                cx,
                            );
                            return;
                        }
                    }
                    this.pending_password = None;
                    let target = this.password_oneshot_target.take();
                    let jump = this.password_oneshot_jump.take();
                    this.finish_password_action(
                        *profile_id,
                        target,
                        jump,
                        *role,
                        password.clone(),
                        action,
                        window,
                        cx,
                    );
                    cx.notify();
                }
            }
        }));
        self.password_prompt = Some(prompt);
        self.show_settings = false;
        self.show_ssh_form = false;
        self.show_wsl_form = false;
        if !keep_docker_picker {
            self.show_docker_picker = false;
        }
        self.show_local_form = false;
        cx.notify();
        cx.defer_in(window, |this, window, cx| {
            if let Some(prompt) = this.password_prompt.as_ref() {
                prompt.read(cx).focus(window);
            }
        });
    }

    fn finish_password_action(
        &mut self,
        profile_id: uuid::Uuid,
        target_password: Option<String>,
        jump_password: Option<String>,
        last_role: SshPasswordRole,
        last_password: String,
        action: PendingPasswordAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        let font_family = self.store.read(cx).settings.font_family.clone();
        let profile = self
            .store
            .read(cx)
            .workspace
            .find_profile(profile_id)
            .cloned();

        // Prefer accumulated oneshots; fall back to the password just submitted.
        let target = target_password.or_else(|| {
            (last_role == SshPasswordRole::Target).then_some(last_password.clone())
        });
        let jump = jump_password.or_else(|| {
            (last_role == SshPasswordRole::Jump).then_some(last_password.clone())
        });

        match action {
            PendingPasswordAction::Open => {
                if let Some(profile) = profile {
                    self.tabs.update(cx, |m, cx| {
                        m.open_ssh_with_overrides(&profile, target, jump, &font_family, cx);
                    });
                    self.persist_tabs(cx);
                }
            }
            PendingPasswordAction::ReconnectTab(tab_id) => {
                let (t, j) = match (target, jump) {
                    (None, None) => match last_role {
                        SshPasswordRole::Target => (Some(last_password), None),
                        SshPasswordRole::Jump => (None, Some(last_password)),
                    },
                    (t, j) => (t, j),
                };
                self.tabs.update(cx, |m, cx| {
                    m.reconnect_with_overrides(tab_id, None, t, j, &store, cx);
                });
            }
            PendingPasswordAction::ReconnectPane(pane_id) => {
                let (t, j) = match (target, jump) {
                    (None, None) => match last_role {
                        SshPasswordRole::Target => (Some(last_password), None),
                        SshPasswordRole::Jump => (None, Some(last_password)),
                    },
                    (t, j) => (t, j),
                };
                self.tabs.update(cx, |m, cx| {
                    m.reconnect_pane_with_overrides(pane_id, t, j, &store, cx);
                });
            }
            PendingPasswordAction::DuplicateTab => {
                let result = self.tabs.update(cx, |m, cx| {
                    m.duplicate_active_ephemeral(&store, target, jump, window, cx)
                });
                if matches!(result, SessionOpResult::Done) {
                    self.persist_tabs(cx);
                }
            }
            PendingPasswordAction::SplitPane { pane_id, direction } => {
                let (t, j) = match (target, jump) {
                    (None, None) => match last_role {
                        SshPasswordRole::Target => (Some(last_password), None),
                        SshPasswordRole::Jump => (None, Some(last_password)),
                    },
                    (t, j) => (t, j),
                };
                let _ = self.tabs.update(cx, |m, cx| {
                    m.split_pane_with_overrides(
                        pane_id, direction, t, j, &store, window, cx,
                    )
                });
            }
            PendingPasswordAction::DockerList { profile_id } => {
                let pw = target.unwrap_or(last_password);
                self.docker_picker.update(cx, |p, cx| {
                    p.continue_ssh_list(profile_id, pw, cx);
                });
                self.show_docker_picker = true;
                cx.defer_in(window, |this, window, cx| {
                    this.docker_picker.read(cx).focus(window);
                });
            }
        }
    }

    fn handle_session_op_result(
        &mut self,
        result: SessionOpResult,
        action: PendingPasswordAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            SessionOpResult::Done => {
                if matches!(
                    action,
                    PendingPasswordAction::DuplicateTab | PendingPasswordAction::Open
                ) {
                    self.persist_tabs(cx);
                }
            }
            SessionOpResult::NeedsPassword {
                profile_id,
                title,
                role,
            } => {
                self.password_oneshot_target = None;
                self.password_oneshot_jump = None;
                let title = self
                    .store
                    .read(cx)
                    .workspace
                    .find_profile(profile_id)
                    .map(|p| Self::password_prompt_title(p, role))
                    .unwrap_or(title);
                self.show_password_prompt(profile_id, title, role, action, window, cx);
            }
        }
    }

    fn request_split_pane(
        &mut self,
        pane_id: uuid::Uuid,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        let result = self.tabs.update(cx, |m, cx| {
            m.split_pane(pane_id, direction, &store, window, cx)
        });
        self.handle_session_op_result(
            result,
            PendingPasswordAction::SplitPane { pane_id, direction },
            window,
            cx,
        );
    }

    fn request_duplicate_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let result = self.tabs.update(cx, |m, cx| {
            m.duplicate_active_ephemeral(&store, None, None, window, cx)
        });
        self.handle_session_op_result(
            result,
            PendingPasswordAction::DuplicateTab,
            window,
            cx,
        );
    }

    fn request_reconnect_tab(
        &mut self,
        tab_id: uuid::Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let candidates: Vec<(uuid::Uuid, String, bool, bool)> = {
            let tabs = self.tabs.read(cx);
            let Some(tab) = tabs.tabs.iter().find(|t| t.id == tab_id) else {
                return;
            };
            tab.panes
                .values()
                .filter_map(|p| {
                    p.credentials_profile_id().map(|pid| {
                        (
                            pid,
                            p.label.clone(),
                            p.session_password.is_some(),
                            p.session_jump_password.is_some(),
                        )
                    })
                })
                .collect()
        };
        for (pid, _label, have_session_pw, have_jump_pw) in candidates {
            if let Some(profile) = self.store.read(cx).workspace.find_profile(pid).cloned() {
                if let Some(role) =
                    TabManager::ssh_password_need(&profile, have_jump_pw, have_session_pw)
                {
                    self.password_oneshot_target = None;
                    self.password_oneshot_jump = None;
                    self.show_password_prompt(
                        pid,
                        Self::password_prompt_title(&profile, role),
                        role,
                        PendingPasswordAction::ReconnectTab(tab_id),
                        window,
                        cx,
                    );
                    return;
                }
            }
        }
        let store = self.store.clone();
        self.tabs.update(cx, |m, cx| {
            m.reconnect(tab_id, &store, window, cx);
        });
    }

    fn show_host_key_prompt(
        &mut self,
        pane_id: uuid::Uuid,
        mismatch: HostKeyMismatch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.password_prompt = None;
        let prompt = cx.new(|cx| HostKeyPrompt::new(pane_id, mismatch, cx));
        self._subscriptions.push(cx.subscribe_in(
            &prompt,
            window,
            move |this, _, event: &HostKeyPromptEvent, window, cx| match event {
                HostKeyPromptEvent::Cancel => {
                    this.host_key_prompt = None;
                    cx.notify();
                }
                HostKeyPromptEvent::Trust { pane_id, mismatch } => {
                    let pane_id = *pane_id;
                    // Tiny JSON write; shared KNOWN_HOSTS_LOCK with SSH check path.
                    match known_hosts::trust_host(
                        &mismatch.host,
                        mismatch.port,
                        &mismatch.offered,
                    ) {
                        Ok(()) => {
                            this.host_key_prompt = None;
                            this.set_toast(
                                format!("Trusted new host key for {}", mismatch.endpoint()),
                                cx,
                            );
                            this.request_reconnect_pane(pane_id, window, cx);
                        }
                        Err(err) => {
                            this.set_toast(format!("Could not update known_hosts: {err:#}"), cx);
                        }
                    }
                    cx.notify();
                }
            },
        ));
        self.host_key_prompt = Some(prompt);
        cx.notify();
        cx.defer_in(window, |this, window, cx| {
            if let Some(prompt) = this.host_key_prompt.as_ref() {
                prompt.read(cx).focus(window);
            }
        });
    }

    fn request_reconnect_pane(
        &mut self,
        pane_id: uuid::Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt = {
            let tabs = self.tabs.read(cx);
            tabs.tabs.iter().find_map(|t| {
                let p = t.panes.get(&pane_id)?;
                p.credentials_profile_id().map(|pid| {
                    (
                        pid,
                        p.label.clone(),
                        p.session_password.is_some(),
                        p.session_jump_password.is_some(),
                    )
                })
            })
        };
        if let Some((pid, _label, have_session_pw, have_jump_pw)) = prompt {
            if let Some(profile) = self.store.read(cx).workspace.find_profile(pid).cloned() {
                if let Some(role) =
                    TabManager::ssh_password_need(&profile, have_jump_pw, have_session_pw)
                {
                    self.password_oneshot_target = None;
                    self.password_oneshot_jump = None;
                    self.show_password_prompt(
                        pid,
                        Self::password_prompt_title(&profile, role),
                        role,
                        PendingPasswordAction::ReconnectPane(pane_id),
                        window,
                        cx,
                    );
                    return;
                }
            }
        }
        let store = self.store.clone();
        self.tabs.update(cx, |m, cx| {
            m.reconnect_pane(pane_id, &store, window, cx);
        });
    }

    fn new_local_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        self.tabs.update(cx, |m, cx| {
            m.open_ephemeral_local(&store, window, cx);
        });
        self.persist_tabs(cx);
    }

    fn open_local_form(
        &mut self,
        profile_id: uuid::Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_save_as_tab = None;
        self.local_form
            .update(cx, |f, cx| f.load_for_edit(profile_id, cx));
        self.show_local_form = true;
        self.show_ssh_form = false;
        self.show_wsl_form = false;
        self.show_docker_picker = false;
        self.show_settings = false;
        self.password_prompt = None;
        cx.notify();
        cx.defer_in(window, |this, window, cx| {
            this.local_form.read(cx).focus(window);
        });
    }

    /// Explicit Tab **Save**: single pane → common cwd; multi-pane → layout+panes.
    fn save_cwd_to_profile(&mut self, tab_id: uuid::Uuid, cx: &mut Context<Self>) {
        use crate::ui::tab_manager::TabSaveCapture;

        let Some(capture) = self.tabs.update(cx, |m, cx| {
            m.capture_tab_for_profile_save(tab_id, cx)
        }) else {
            self.set_toast("Nothing to save", cx);
            return;
        };

        match capture {
            TabSaveCapture::CommonCwd { profile_id, cwd } => {
                let Some(cwd) = cwd.filter(|s| !s.trim().is_empty()) else {
                    self.set_toast("No cwd to save", cx);
                    return;
                };
                let path_label = cwd.clone();
                let ok = self.store.update(cx, |s, cx| {
                    let ok = s.update_profile_common_cwd(profile_id, Some(cwd), cx);
                    if ok {
                        // Single-pane Save clears any previous multi-pane snapshot.
                        if let Some(p) = s.workspace.find_profile_mut(profile_id) {
                            p.clear_saved_tab();
                        }
                        s.persist_now();
                    }
                    ok
                });
                if ok {
                    self.set_toast(format!("Saved successfully · {path_label}"), cx);
                } else {
                    self.set_toast("Could not save profile", cx);
                }
            }
            TabSaveCapture::TabSnapshot {
                profile_id,
                layout,
                panes,
            } => {
                let n = panes.len();
                let ok = self.store.update(cx, |s, cx| {
                    s.set_profile_saved_tab(profile_id, layout, panes, cx)
                });
                if ok {
                    self.set_toast(format!("Saved successfully · {n} panes"), cx);
                } else {
                    self.set_toast("Could not save tab layout", cx);
                }
            }
        }
    }

    /// Open New-style dialog for Save As… (Local form or SSH form).
    fn begin_save_as(
        &mut self,
        tab_id: uuid::Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let snap = self.tabs.read(cx).tabs.iter().find(|t| t.id == tab_id).and_then(|t| {
            t.panes.get(&t.focused).map(|p| {
                let cwd = p
                    .terminal
                    .as_ref()
                    .and_then(|term| term.read(cx).working_directory());
                (
                    p.kind.clone(),
                    p.label.clone(),
                    cwd,
                    p.session_password.clone(),
                )
            })
        });
        let Some((kind, label, cwd, session_password)) = snap else {
            self.set_toast("Nothing to save", cx);
            return;
        };

        self.pending_save_as_tab = Some(tab_id);
        self.show_settings = false;
        self.password_prompt = None;

        match kind {
            ProfileKind::Local { .. } => {
                self.local_form.update(cx, |f, cx| {
                    f.load_for_save_as(label, kind, cwd, cx);
                });
                self.show_local_form = true;
                self.show_ssh_form = false;
                self.show_wsl_form = false;
                self.show_docker_picker = false;
                cx.notify();
                cx.defer_in(window, |this, window, cx| {
                    this.local_form.read(cx).focus(window);
                });
            }
            ProfileKind::Ssh { .. } => {
                self.ssh_form.update(cx, |f, cx| {
                    f.load_for_save_as(label, kind, session_password, cx);
                });
                self.show_ssh_form = true;
                self.show_local_form = false;
                self.show_wsl_form = false;
                self.show_docker_picker = false;
                cx.notify();
                cx.defer_in(window, |this, window, cx| {
                    this.ssh_form.read(cx).focus(window);
                });
            }
        }
    }

    /// After Save As dialog creates a profile: bind the pending tab. Returns true if handled.
    fn finish_pending_save_as(
        &mut self,
        profile_id: uuid::Uuid,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(tab_id) = self.pending_save_as_tab.take() else {
            return false;
        };
        let was_bound = self
            .tabs
            .read(cx)
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .and_then(|t| t.panes.get(&t.focused))
            .is_some_and(|p| p.profile_id.is_some());
        let name = self
            .store
            .read(cx)
            .workspace
            .find_profile(profile_id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "Profile".into());
        self.tabs.update(cx, |m, cx| {
            if was_bound {
                m.rebind_focused_and_ephemeral_to_profile(tab_id, profile_id, name.clone(), cx);
            } else {
                m.bind_ephemeral_panes_in_tab(tab_id, profile_id, name.clone(), cx);
            }
        });

        // Copy multi-pane snapshot onto the new profile (single pane already has form cwd).
        if let Some(capture) = self.tabs.update(cx, |m, cx| {
            m.capture_tab_for_profile_save(tab_id, cx)
        }) {
            use crate::ui::tab_manager::TabSaveCapture;
            match capture {
                TabSaveCapture::TabSnapshot {
                    layout, panes, ..
                } => {
                    self.store.update(cx, |s, cx| {
                        s.set_profile_saved_tab(profile_id, layout, panes, cx);
                    });
                }
                TabSaveCapture::CommonCwd { .. } => {}
            }
        }

        self.persist_tabs(cx);
        self.set_toast("Saved successfully", cx);
        true
    }

    /// Flush open tabs to disk (Ctrl+S / debounce / quit).
    /// Bound Local start directories are **not** overwritten from live shell cwd.
    pub fn flush_persist(&mut self, cx: &mut App) {
        self.flush_persist_inner(cx);
    }

    /// Quit/close flush (no process_cwd — see WINDOW_CLOSE_HANG).
    pub fn flush_persist_for_quit(&mut self, cx: &mut App) {
        self.flush_persist_inner(cx);
    }

    fn flush_persist_inner(&mut self, cx: &mut App) {
        let sidebar_width = self.sidebar_width;
        let sidebar_visible = self.sidebar_visible;
        let context_panel_width = self.context_panel_width;
        let context_panel_visible = self.context_panel_visible;
        let (tabs, active, font_size) = self.tabs.update(cx, |m, _cx| {
            let (tabs, active) = m.snapshot_for_persist();
            (tabs, active, m.font_size)
        });
        self.context_panel
            .update(cx, |panel, _cx| panel.flush_transfer_history());
        self.store.update(cx, |s, _cx| {
            s.ui_state.sidebar_width = sidebar_width;
            s.ui_state.sidebar_visible = sidebar_visible;
            s.ui_state.context_panel_width = context_panel_width;
            s.ui_state.context_panel_visible = context_panel_visible;
            s.ui_state.font_size = font_size;
            s.settings.font_size = font_size;
            s.sync_open_tabs(&tabs, active);
            s.persist_now();
        });
    }

    fn persist_tabs(&mut self, cx: &mut Context<Self>) {
        AppBus::emit(&self.app_bus, AppBusEvent::PersistRequested, cx);
    }

    fn request_quit(&mut self, cx: &mut Context<Self>) {
        AppBus::emit(&self.app_bus, AppBusEvent::WillQuit, cx);
    }

    fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_visible = !self.sidebar_visible;
        let visible = self.sidebar_visible;
        self.store.update(cx, |s, cx| {
            s.ui_state.sidebar_visible = visible;
            s.mark_dirty();
            cx.notify();
        });
        self.persist_tabs(cx);
        if visible {
            self.sidebar.read(cx).focus_handle(cx).focus(window);
        } else if let Some(term) = self
            .tabs
            .read(cx)
            .active_tab()
            .and_then(|t| t.focused_pane())
            .and_then(|p| p.terminal.as_ref())
        {
            term.read(cx).focus_handle().focus(window);
        }
        cx.notify();
    }

    /// One-time: first Connected SSH session opens the Files panel with a short tip.
    fn maybe_auto_show_files_for_ssh(&mut self, cx: &mut Context<Self>) {
        if self.store.read(cx).ui_state.files_intro_shown {
            return;
        }
        let is_ssh_connected = self.tabs.read(cx).active_tab().is_some_and(|t| {
            t.focused_pane().is_some_and(|p| {
                matches!(p.kind, crate::model::ProfileKind::Ssh { .. })
                    && matches!(p.state, ConnectionState::Connected)
            })
        });
        if !is_ssh_connected {
            return;
        }
        self.store.update(cx, |s, _| {
            s.ui_state.files_intro_shown = true;
            s.mark_dirty();
        });
        if !self.context_panel_visible {
            self.context_panel_visible = true;
            self.store.update(cx, |s, _| {
                s.ui_state.context_panel_visible = true;
            });
        }
        self.set_toast(
            "Files panel — browse & transfer over SFTP (Ctrl+Shift+B to hide)",
            cx,
        );
        self.persist_tabs(cx);
        cx.notify();
    }

    /// Sidebar highlight follows the focused pane’s Bound profile (or auth source).
    fn sync_sidebar_to_active_pane(&mut self, cx: &mut Context<Self>) {
        let profile_id = {
            let tabs = self.tabs.read(cx);
            let Some(pane) = tabs.active_tab().and_then(|t| t.focused_pane()) else {
                self.store
                    .update(cx, |s, cx| s.reveal_active_profile(None, cx));
                return;
            };
            let candidate = pane.profile_id.or(pane.auth_profile_id);
            let store = self.store.read(cx);
            candidate.filter(|id| {
                store
                    .workspace
                    .find_profile(*id)
                    .is_some_and(|p| p.kind.visible_in_sidebar())
            })
        };
        self.store
            .update(cx, |s, cx| s.reveal_active_profile(profile_id, cx));
    }

    fn toggle_context_panel(&mut self, cx: &mut Context<Self>) {
        self.context_panel_visible = !self.context_panel_visible;
        let visible = self.context_panel_visible;
        self.store.update(cx, |s, cx| {
            s.ui_state.context_panel_visible = visible;
            s.mark_dirty();
            cx.notify();
        });
        self.persist_tabs(cx);
        cx.notify();
    }

    fn set_toast(&mut self, msg: impl Into<SharedString>, cx: &mut Context<Self>) {
        let msg = msg.into();
        self.status_bar.update(cx, |bar, cx| bar.set_toast(msg, cx));
    }

    fn export_workspace(&mut self, cx: &mut Context<Self>) {
        let ws = self.store.read(cx).workspace.clone();
        cx.spawn(async move |this, cx| {
            let path = rfd::AsyncFileDialog::new()
                .set_title("Export Loom workspace")
                .set_file_name("loom-workspace.json")
                .add_filter("JSON", &["json"])
                .save_file()
                .await;

            this.update(cx, |this, cx| {
                match path {
                    Some(handle) => {
                        let path = handle.path().to_path_buf();
                        match export_workspace_to(&path, &ws) {
                            Ok(()) => {
                                this.set_toast(format!("Exported to {}", path.display()), cx);
                            }
                            Err(err) => {
                                this.set_toast(format!("Export failed: {err:#}"), cx);
                            }
                        }
                    }
                    None => {
                        this.set_toast("Export cancelled", cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn import_workspace(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let path = rfd::AsyncFileDialog::new()
                .set_title("Import Loom workspace (replaces current)")
                .add_filter("JSON", &["json"])
                .pick_file()
                .await;

            this.update(cx, |this, cx| {
                match path {
                    Some(handle) => {
                        let path = handle.path().to_path_buf();
                        match import_workspace_from(&path) {
                            Ok(ws) => {
                                this.store.update(cx, |s, cx| s.replace_workspace(ws, cx));
                                this.tabs.update(cx, |m, cx| {
                                    m.tabs.clear();
                                    m.active = None;
                                    cx.notify();
                                });
                                this.show_settings = false;
                                this.set_toast(format!("Imported from {}", path.display()), cx);
                            }
                            Err(err) => {
                                this.set_toast(format!("Import failed: {err:#}"), cx);
                            }
                        }
                    }
                    None => {
                        this.set_toast("Import cancelled", cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }
}

impl Focusable for WorkspaceView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_menus_open = self.tab_bar.read(cx).has_open_menu();
        div()
            .key_context("Loom")
            // Do not track_focus on the root — that steals keyboard focus from the
            // terminal. App shortcuts still dispatch via key_context while a child
            // (terminal / sidebar) holds focus.
            .size_full()
            .flex()
            .flex_col()
            .relative()
            .bg(theme::BG)
            .text_color(theme::TEXT)
            .on_action(cx.listener(|this, _: &NewLocalTab, window, cx| {
                this.new_local_tab(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                // Zed-like: close focused pane first; last pane closes the tab.
                this.tabs.update(cx, |m, cx| m.close_active(window, cx));
                this.persist_tabs(cx);
            }))
            .on_action(cx.listener(|this, _: &SplitLeft, window, cx| {
                if let Some(pane_id) = this.tabs.read(cx).active_tab().map(|t| t.focused) {
                    this.request_split_pane(
                        pane_id,
                        crate::ui::pane_layout::SplitDirection::Left,
                        window,
                        cx,
                    );
                }
            }))
            .on_action(cx.listener(|this, _: &SplitRight, window, cx| {
                if let Some(pane_id) = this.tabs.read(cx).active_tab().map(|t| t.focused) {
                    this.request_split_pane(
                        pane_id,
                        crate::ui::pane_layout::SplitDirection::Right,
                        window,
                        cx,
                    );
                }
            }))
            .on_action(cx.listener(|this, _: &SplitUp, window, cx| {
                if let Some(pane_id) = this.tabs.read(cx).active_tab().map(|t| t.focused) {
                    this.request_split_pane(
                        pane_id,
                        crate::ui::pane_layout::SplitDirection::Up,
                        window,
                        cx,
                    );
                }
            }))
            .on_action(cx.listener(|this, _: &SplitDown, window, cx| {
                if let Some(pane_id) = this.tabs.read(cx).active_tab().map(|t| t.focused) {
                    this.request_split_pane(
                        pane_id,
                        crate::ui::pane_layout::SplitDirection::Down,
                        window,
                        cx,
                    );
                }
            }))
            .on_action(cx.listener(|this, _: &ActivatePaneLeft, window, cx| {
                this.tabs.update(cx, |m, cx| {
                    m.activate_pane_in_direction(
                        crate::ui::pane_layout::SplitDirection::Left,
                        window,
                        cx,
                    );
                });
            }))
            .on_action(cx.listener(|this, _: &ActivatePaneRight, window, cx| {
                this.tabs.update(cx, |m, cx| {
                    m.activate_pane_in_direction(
                        crate::ui::pane_layout::SplitDirection::Right,
                        window,
                        cx,
                    );
                });
            }))
            .on_action(cx.listener(|this, _: &ActivatePaneUp, window, cx| {
                this.tabs.update(cx, |m, cx| {
                    m.activate_pane_in_direction(
                        crate::ui::pane_layout::SplitDirection::Up,
                        window,
                        cx,
                    );
                });
            }))
            .on_action(cx.listener(|this, _: &ActivatePaneDown, window, cx| {
                this.tabs.update(cx, |m, cx| {
                    m.activate_pane_in_direction(
                        crate::ui::pane_layout::SplitDirection::Down,
                        window,
                        cx,
                    );
                });
            }))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| {
                this.tabs.update(cx, |m, cx| m.next_tab(window, cx));
                this.persist_tabs(cx);
            }))
            .on_action(cx.listener(|this, _: &PrevTab, window, cx| {
                this.tabs.update(cx, |m, cx| m.prev_tab(window, cx));
                this.persist_tabs(cx);
            }))
            .on_action(cx.listener(|this, _: &DuplicateTab, window, cx| {
                this.request_duplicate_tab(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SaveWorkspace, _, cx| {
                this.persistence.update(cx, |p, cx| p.flush_now(cx));
                this.set_toast("Workspace saved", cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSettings, _, cx| {
                this.show_settings = !this.show_settings;
                if this.show_settings {
                    this.show_ssh_form = false;
                    this.show_wsl_form = false;
                    this.show_docker_picker = false;
                    this.show_local_form = false;
                    this.password_prompt = None;
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, window, cx| {
                this.toggle_sidebar(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleContextPanel, _, cx| {
                this.toggle_context_panel(cx);
            }))
            .on_action(cx.listener(|this, _: &ExportWorkspace, _, cx| {
                this.export_workspace(cx);
            }))
            .on_action(cx.listener(|this, _: &ImportWorkspace, _, cx| {
                this.import_workspace(cx);
            }))
            .on_action(cx.listener(|this, _: &QuitApp, _, cx| {
                this.request_quit(cx);
            }))
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| {
                let size = this.tabs.read(cx).font_size + 1.0;
                this.tabs.update(cx, |m, cx| m.set_font_size(size, cx));
                this.persist_tabs(cx);
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| {
                let size = this.tabs.read(cx).font_size - 1.0;
                this.tabs.update(cx, |m, cx| m.set_font_size(size, cx));
                this.persist_tabs(cx);
            }))
            .on_action(cx.listener(|this, _: &ZoomReset, _, cx| {
                this.tabs.update(cx, |m, cx| m.set_font_size(14.0, cx));
                this.persist_tabs(cx);
            }))
            .on_action(cx.listener(|this, _: &RenameFocused, window, cx| {
                // F2 only renames sidebar profile/group — tab titles are context-menu only.
                match this.store.read(cx).selection {
                    Selection::Profile(_) | Selection::Group(_) => {
                        this.sidebar.update(cx, |s, cx| {
                            s.begin_rename(cx);
                        });
                        this.sidebar.read(cx).focus_handle(cx).focus(window);
                    }
                    Selection::None => {}
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    let mut changed = false;
                    if this.resizing_sidebar {
                        this.resizing_sidebar = false;
                        changed = true;
                    }
                    if this.context_resize.take().is_some() {
                        changed = true;
                    }
                    if changed {
                        this.persist_tabs(cx);
                        cx.notify();
                    }
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if this.resizing_sidebar {
                    this.sidebar_width = f32::from(event.position.x).max(0.0);
                    cx.notify();
                }
                if let Some(drag) = this.context_resize.as_ref() {
                    let x: f32 = event.position.x.into();
                    let dx = drag.start_x - x;
                    this.context_panel_width = (drag.start_width + dx).max(0.0);
                    cx.notify();
                }
            }))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .when(self.sidebar_visible, |d| {
                        d.child(
                            div()
                                .w(px(self.sidebar_width))
                                .h_full()
                                .child(self.sidebar.clone()),
                        )
                        .child(
                            div()
                                .id("sidebar-resizer")
                                .w(px(4.0))
                                .h_full()
                                .cursor(CursorStyle::ResizeColumn)
                                .hover(|s| s.bg(theme::ACCENT))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.resizing_sidebar = true;
                                        cx.notify();
                                    }),
                                ),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .h_full()
                            .min_w_0()
                            .child(self.tab_bar.clone())
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .child(self.terminal_pane.clone()),
                            ),
                    )
                    .when(self.context_panel_visible, |d| {
                        d.child(
                            div()
                                .id("context-resizer")
                                .w(px(4.0))
                                .h_full()
                                .cursor(CursorStyle::ResizeColumn)
                                .hover(|s| s.bg(theme::ACCENT))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                        this.context_resize = Some(ContextResizeDrag {
                                            start_x: event.position.x.into(),
                                            start_width: this.context_panel_width,
                                        });
                                        cx.notify();
                                    }),
                                ),
                        )
                        .child(
                            div()
                                .w(px(self.context_panel_width))
                                .h_full()
                                .child(self.context_panel.clone()),
                        )
                    }),
            )
            .child(self.status_bar.clone())
            .when(self.show_settings, |d| d.child(self.settings.clone()))
            .when(self.show_ssh_form, |d| d.child(self.ssh_form.clone()))
            .when(self.show_wsl_form, |d| d.child(self.wsl_form.clone()))
            .when(self.show_docker_picker, |d| d.child(self.docker_picker.clone()))
            .when(self.show_local_form, |d| d.child(self.local_form.clone()))
            .when_some(self.password_prompt.clone(), |d, prompt| d.child(prompt))
            .when_some(self.host_key_prompt.clone(), |d, prompt| d.child(prompt))
            // Full-window backdrop under TabBar menus (priority 0); menu uses priority 1.
            .when(tab_menus_open, |d| {
                d.child(
                    deferred(
                        div()
                            .id("tab-menu-backdrop")
                            .absolute()
                            .top_0()
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.tab_bar.update(cx, |tb, cx| tb.close_all_menus(cx));
                                    cx.stop_propagation();
                                }),
                            )
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(|this, _, _, cx| {
                                    this.tab_bar.update(cx, |tb, cx| tb.close_all_menus(cx));
                                    cx.stop_propagation();
                                }),
                            ),
                    )
                    .with_priority(0),
                )
            })
    }
}

use std::collections::HashMap;
use std::sync::Arc;
use std::thread;

use gpui::prelude::*;
use gpui::*;
use portable_pty::ChildKiller;
use uuid::Uuid;

use crate::model::{
    AnsiPalette, ConnectionState, PaneSnapshot, PortForwardRule, Profile, ProfileKind,
    SavedPaneLayout, SshAuth,
};
use crate::platform;
use crate::session::credentials;
use crate::session::forward::ForwardHandle;
use crate::session::local::{LocalPty, resolve_shell, teardown_pty};
use crate::session::known_hosts::HostKeyMismatch;
use crate::session::ssh::{self, SshAuthMaterial, SshConnectParams, SshJumpParams};
use crate::session::wsl;
use crate::shared::theme;
use crate::terminal::{ColorPalette, TerminalConfig, TerminalSplitDirection, TerminalView, TerminalViewEvent};
use crate::ui::app_bus::{AppBus, AppBusEvent};
use crate::ui::pane_layout::{PaneLayout, RemoveResult, SplitDirection};
use crate::ui::password_prompt::SshPasswordRole;
use crate::ui::workspace_store::WorkspaceStore;

pub struct PaneSession {
    pub id: Uuid,
    /// `None` = ephemeral (not in sidebar, not restored on restart).
    pub profile_id: Option<Uuid>,
    /// Keyring / Bound-profile lookups for ephemeral SSH clones (duplicate / split).
    /// Bound panes leave this `None` and use [`Self::profile_id`].
    pub auth_profile_id: Option<Uuid>,
    /// In-memory SSH password for this pane only (never persisted).
    /// Set on successful resolve; cloned on Split / Duplicate so siblings need not re-prompt.
    pub session_password: Option<String>,
    /// In-memory jump-host password for this pane only (never persisted).
    /// Same lifetime rules as [`Self::session_password`].
    pub session_jump_password: Option<String>,
    /// In-memory sudo password for elevated transfers (never persisted / keyring).
    /// Set after a successful “Retry with sudo”; cleared on disconnect of the pane.
    pub session_sudo_password: Option<String>,
    /// Connection snapshot for spawn / reconnect / Save to….
    pub kind: ProfileKind,
    /// Display name (profile name or ephemeral label).
    pub label: String,
    pub state: ConnectionState,
    pub status_message: String,
    pub terminal: Option<Entity<TerminalView>>,
    pub pty_master: Option<Arc<parking_lot::Mutex<Box<dyn portable_pty::MasterPty + Send>>>>,
    pub pty_killer: Option<Box<dyn ChildKiller + Send + Sync>>,
    /// Shared with `TerminalView` so teardown can drop the write end off the UI thread.
    pub pty_writer: Option<Arc<parking_lot::Mutex<Box<dyn std::io::Write + Send>>>>,
    pub ssh_shutdown: Option<flume::Sender<()>>,
    /// Same-session SFTP handle (SSH panes only).
    pub ssh_sftp: Option<crate::session::sftp::SftpHandle>,
    /// Connect info for per-transfer SSH connections (SSH panes only).
    pub ssh_transfer_target: Option<crate::session::sftp::TransferTarget>,
    /// Same-session Local port forwards (SSH panes only).
    pub ssh_forwards: Option<crate::session::forward::ForwardHandle>,
    /// Silent local/WSL auto-restarts left before we surface Failed (refills on Connected).
    local_auto_restarts_left: u8,
    _term_subscriptions: Vec<Subscription>,
}

/// How many times a local/WSL pane may silently respawn after PTY exit.
const LOCAL_AUTO_RESTART_BUDGET: u8 = 3;

impl PaneSession {
    /// Profile id for keyring / workspace lookups (Bound id, or inherited for ephemeral SSH).
    pub fn credentials_profile_id(&self) -> Option<Uuid> {
        self.profile_id.or(self.auth_profile_id)
    }
}

fn session_password_from_auth(auth: &SshAuthMaterial) -> Option<String> {
    match auth {
        SshAuthMaterial::Password(p) => Some(p.clone()),
        SshAuthMaterial::PrivateKey { .. } => None,
    }
}

fn session_jump_password_from(jump: &Option<SshJumpParams>) -> Option<String> {
    jump.as_ref()
        .and_then(|j| session_password_from_auth(&j.auth))
}

pub struct TabSession {
    pub id: Uuid,
    pub title: String,
    pub panes: HashMap<Uuid, PaneSession>,
    pub layout: PaneLayout,
    pub focused: Uuid,
    /// When set, only this leaf is shown full-size (Zed zoom); layout tree is kept.
    pub zoomed: Option<Uuid>,
}

/// Split / duplicate may need a password before they can proceed.
#[derive(Clone, Debug)]
pub enum SessionOpResult {
    Done,
    NeedsPassword {
        profile_id: Uuid,
        title: String,
        role: SshPasswordRole,
    },
}

impl TabSession {
    pub fn focused_pane(&self) -> Option<&PaneSession> {
        self.panes.get(&self.focused)
    }

    pub fn focused_pane_mut(&mut self) -> Option<&mut PaneSession> {
        self.panes.get_mut(&self.focused)
    }

    pub fn display_state(&self) -> ConnectionState {
        self.focused_pane()
            .map(|p| p.state)
            .unwrap_or(ConnectionState::Idle)
    }

    /// Bound profile id for this tab (focused pane, else any Bound leaf).
    pub fn bound_profile_id(&self) -> Option<Uuid> {
        self.focused_pane()
            .and_then(|p| p.profile_id)
            .or_else(|| self.panes.values().find_map(|p| p.profile_id))
    }
}

pub struct TabManager {
    pub tabs: Vec<TabSession>,
    pub active: Option<Uuid>,
    pub font_size: f32,
    pub show_line_numbers: bool,
    pub show_line_times: bool,
    pub ansi_palette: AnsiPalette,
    app_bus: Entity<AppBus>,
}

/// Result of capturing a Bound tab for explicit **Save**.
#[derive(Clone, Debug)]
pub enum TabSaveCapture {
    /// Single pane → update common cwd only; clear layout/panes.
    CommonCwd {
        profile_id: Uuid,
        cwd: Option<String>,
    },
    /// Multi-pane → write layout + pane cwds (common cwd unchanged).
    TabSnapshot {
        profile_id: Uuid,
        layout: SavedPaneLayout,
        panes: Vec<PaneSnapshot>,
    },
}

impl TabManager {
    pub fn new(
        font_size: f32,
        show_line_numbers: bool,
        show_line_times: bool,
        ansi_palette: AnsiPalette,
        app_bus: Entity<AppBus>,
    ) -> Self {
        Self {
            tabs: Vec::new(),
            active: None,
            font_size,
            show_line_numbers,
            show_line_times,
            ansi_palette,
            app_bus,
        }
    }

    pub fn active_index(&self) -> usize {
        self.active
            .and_then(|id| self.tabs.iter().position(|t| t.id == id))
            .unwrap_or(0)
    }

    pub fn active_tab(&self) -> Option<&TabSession> {
        let id = self.active?;
        self.tabs.iter().find(|t| t.id == id)
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut TabSession> {
        let id = self.active?;
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    pub fn open_profile(
        &mut self,
        profile: &Profile,
        default_shell: Option<&str>,
        font_family: &str,
        store: &Entity<WorkspaceStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((layout, panes)) = profile.saved_tab() {
            self.open_profile_saved_tab(
                profile,
                layout,
                panes,
                default_shell,
                font_family,
                store,
                window,
                cx,
            );
            return;
        }
        self.open_profile_single(
            profile,
            default_shell,
            font_family,
            store,
            None,
            window,
            cx,
        );
    }

    fn open_profile_single(
        &mut self,
        profile: &Profile,
        default_shell: Option<&str>,
        font_family: &str,
        store: &Entity<WorkspaceStore>,
        cwd_override: Option<String>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &profile.kind {
            ProfileKind::Local { .. } => {
                let cwd = cwd_override
                    .filter(|s| !s.trim().is_empty())
                    .map(std::path::PathBuf::from)
                    .or_else(|| match &profile.kind {
                        ProfileKind::Local { cwd, .. } => cwd.clone(),
                        _ => None,
                    });
                // Always Connecting → background spawn (parity with SSH / WSL).
                self.begin_local_async(
                    Some(profile.id),
                    &profile.kind,
                    &profile.name,
                    default_shell,
                    font_family,
                    store,
                    cwd,
                    cx,
                );
            }
            ProfileKind::Ssh { .. } => {
                let cwd = cwd_override
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| profile.kind.common_cwd());
                match (
                    resolve_ssh_auth(profile, None),
                    resolve_jump_params(profile, None),
                ) {
                    (Ok(Some(auth)), Ok(jump)) => {
                        if profile.kind.ssh_jump().is_some() && jump.is_none() {
                            self.push_failed(profile, "jump password required".into(), cx);
                        } else {
                            self.begin_ssh(profile, auth, jump, font_family, cwd, cx);
                        }
                    }
                    (Ok(None), _) => self.push_failed(profile, "password required".into(), cx),
                    (Err(err), _) | (_, Err(err)) => {
                        self.push_failed(profile, format!("{err:#}"), cx)
                    }
                }
            }
        }
    }

    /// Restore a multi-pane saved tab snapshot.
    fn open_profile_saved_tab(
        &mut self,
        profile: &Profile,
        layout: &SavedPaneLayout,
        panes: &[PaneSnapshot],
        default_shell: Option<&str>,
        font_family: &str,
        store: &Entity<WorkspaceStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let common = profile.kind.common_cwd();
        let leaf_count = panes.len();
        if leaf_count == 0 || layout.leaf_count() != leaf_count {
            self.open_profile_single(
                profile,
                default_shell,
                font_family,
                store,
                None,
                window,
                cx,
            );
            return;
        }

        match &profile.kind {
            ProfileKind::Local { .. } => {
                // All Local (plain / WSL / Docker): placeholders + async attach so the UI
                // thread is not blocked by N× CreateProcess (see HARD_PROBLEMS.md).
                let mut leaf_ids = Vec::with_capacity(leaf_count);
                let mut pane_map = HashMap::new();
                for _ in panes {
                    let pane_id = Uuid::new_v4();
                    let status = if profile.kind.is_wsl_local() {
                        "starting WSL…".to_string()
                    } else if profile.kind.is_docker_local() {
                        "starting Docker…".to_string()
                    } else {
                        "starting…".to_string()
                    };
                    let pane = PaneSession {
                        id: pane_id,
                        profile_id: Some(profile.id),
                        auth_profile_id: None,
                        session_password: None,
                        session_jump_password: None,
                        session_sudo_password: None,
                        kind: profile.kind.clone(),
                        label: profile.name.clone(),
                        state: ConnectionState::Connecting,
                        status_message: status,
                        terminal: None,
                        pty_master: None,
                        pty_killer: None,
                        pty_writer: None,
                        ssh_shutdown: None,
                        ssh_sftp: None,
                        ssh_transfer_target: None,
                        ssh_forwards: None,
                        local_auto_restarts_left: LOCAL_AUTO_RESTART_BUDGET,
                        _term_subscriptions: Vec::new(),
                    };
                    leaf_ids.push(pane_id);
                    pane_map.insert(pane_id, pane);
                }
                let Some(tree) = PaneLayout::from_saved(layout, &leaf_ids) else {
                    self.open_profile_single(
                        profile,
                        default_shell,
                        font_family,
                        store,
                        None,
                        window,
                        cx,
                    );
                    return;
                };
                let focused = tree.first_leaf();
                let tab = TabSession {
                    id: Uuid::new_v4(),
                    title: self.unique_tab_title(&profile.name),
                    panes: pane_map,
                    layout: tree,
                    focused,
                    zoomed: None,
                };
                let tab_id = tab.id;
                self.tabs.push(tab);
                self.active = Some(tab_id);
                cx.notify();

                for (i, snap) in panes.iter().enumerate() {
                    let pane_id = leaf_ids[i];
                    let cwd = snap
                        .cwd
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| common.clone())
                        .map(std::path::PathBuf::from);
                    // Docker: host spawn ignores container paths; cd after attach.
                    let post_cd = if profile.kind.is_docker_local() {
                        snap.cwd
                            .clone()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| common.clone())
                    } else {
                        None
                    };
                    self.spawn_local_async_attach(
                        tab_id,
                        pane_id,
                        profile.kind.clone(),
                        default_shell.map(str::to_string),
                        font_family.to_string(),
                        store,
                        cwd,
                        post_cd,
                        cx,
                    );
                }
            }
            ProfileKind::Ssh { .. } => match (
                resolve_ssh_auth(profile, None),
                resolve_jump_params(profile, None),
            ) {
                (Ok(Some(auth)), Ok(jump)) => {
                    if profile.kind.ssh_jump().is_some() && jump.is_none() {
                        self.push_failed(profile, "jump password required".into(), cx);
                    } else {
                        self.begin_ssh_saved_tab(
                            profile, layout, panes, auth, jump, font_family, cx,
                        );
                    }
                }
                (Ok(None), _) => self.push_failed(profile, "password required".into(), cx),
                (Err(err), _) | (_, Err(err)) => {
                    self.push_failed(profile, format!("{err:#}"), cx)
                }
            },
        }
    }

    fn begin_ssh_saved_tab(
        &mut self,
        profile: &Profile,
        layout: &SavedPaneLayout,
        panes: &[PaneSnapshot],
        auth: SshAuthMaterial,
        jump: Option<SshJumpParams>,
        font_family: &str,
        cx: &mut Context<Self>,
    ) {
        let common = profile.kind.common_cwd();
        let leaf_count = panes.len();
        let mut leaf_ids = Vec::with_capacity(leaf_count);
        let mut pane_map = HashMap::new();
        let session_password = session_password_from_auth(&auth);
        for _ in 0..leaf_count {
            let pane_id = Uuid::new_v4();
            if !matches!(profile.kind, ProfileKind::Ssh { .. }) {
                return;
            }
            let pane = PaneSession {
                id: pane_id,
                profile_id: Some(profile.id),
                auth_profile_id: None,
                session_password: session_password.clone(),
                session_jump_password: session_jump_password_from(&jump),
                session_sudo_password: None,
                kind: profile.kind.clone(),
                label: profile.name.clone(),
                state: ConnectionState::Connecting,
                status_message: profile.kind.ssh_connecting_status(),
                terminal: None,
                pty_master: None,
                pty_killer: None,
                pty_writer: None,
                ssh_shutdown: None,
                ssh_sftp: None,
                ssh_transfer_target: None,
                ssh_forwards: None,
                local_auto_restarts_left: 0,
                _term_subscriptions: Vec::new(),
            };
            leaf_ids.push(pane_id);
            pane_map.insert(pane_id, pane);
        }
        let Some(tree) = PaneLayout::from_saved(layout, &leaf_ids) else {
            self.begin_ssh(profile, auth, jump, font_family, common, cx);
            return;
        };
        let focused = tree.first_leaf();
        let tab = TabSession {
            id: Uuid::new_v4(),
            title: self.unique_tab_title(&profile.name),
            panes: pane_map,
            layout: tree,
            focused,
            zoomed: None,
        };
        let tab_id = tab.id;
        self.tabs.push(tab);
        self.active = Some(tab_id);
        cx.notify();

        for (i, snap) in panes.iter().enumerate() {
            let pane_id = leaf_ids[i];
            let initial_cwd = snap
                .cwd
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| common.clone());
            // Only the first leaf starts Profile Local forwards — otherwise N panes
            // fight for the same bind ports.
            self.spawn_ssh_connect(
                tab_id,
                pane_id,
                profile,
                auth.clone(),
                jump.clone(),
                font_family,
                initial_cwd,
                i == 0,
                cx,
            );
        }
    }

    /// Open an SSH profile when credentials are already available (keyring).
    pub fn open_ssh_profile(
        &mut self,
        profile: &Profile,
        font_family: &str,
        cx: &mut Context<Self>,
    ) {
        self.open_ssh_with_overrides(profile, None, None, font_family, cx);
    }

    pub fn open_ssh_with_password(
        &mut self,
        profile: &Profile,
        password: String,
        font_family: &str,
        cx: &mut Context<Self>,
    ) {
        self.open_ssh_with_overrides(profile, Some(password), None, font_family, cx);
    }

    /// Open SSH with optional oneshot passwords (target and/or jump).
    pub fn open_ssh_with_overrides(
        &mut self,
        profile: &Profile,
        target_password: Option<String>,
        jump_password: Option<String>,
        font_family: &str,
        cx: &mut Context<Self>,
    ) {
        let auth = match resolve_ssh_auth(profile, target_password) {
            Ok(Some(auth)) => auth,
            Ok(None) => {
                self.push_failed(profile, "password required".into(), cx);
                return;
            }
            Err(err) => {
                self.push_failed(profile, format!("{err:#}"), cx);
                return;
            }
        };
        let jump = match resolve_jump_params(profile, jump_password) {
            Ok(j) => j,
            Err(err) => {
                self.push_failed(profile, format!("{err:#}"), cx);
                return;
            }
        };
        if profile.kind.ssh_jump().is_some() && jump.is_none() {
            self.push_failed(profile, "jump password required".into(), cx);
            return;
        }
        self.open_ssh_authenticated(profile, auth, jump, font_family, cx);
    }

    fn open_ssh_authenticated(
        &mut self,
        profile: &Profile,
        auth: SshAuthMaterial,
        jump: Option<SshJumpParams>,
        font_family: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some((layout, panes)) = profile.saved_tab() {
            self.begin_ssh_saved_tab(profile, layout, panes, auth, jump, font_family, cx);
            return;
        }
        self.begin_ssh(
            profile,
            auth,
            jump,
            font_family,
            profile.kind.common_cwd(),
            cx,
        );
    }

    /// Next password still required (jump first, then target).
    pub fn ssh_password_need(
        profile: &Profile,
        have_jump_oneshot: bool,
        have_target_oneshot: bool,
    ) -> Option<SshPasswordRole> {
        if let Some(j) = profile.kind.ssh_jump() {
            if matches!(j.auth, SshAuth::Password { .. })
                && !have_jump_oneshot
                && credentials::needs_jump_password_prompt(profile.id)
            {
                return Some(SshPasswordRole::Jump);
            }
        }
        if matches!(
            &profile.kind,
            ProfileKind::Ssh {
                auth: SshAuth::Password { .. },
                ..
            }
        ) && !have_target_oneshot
            && credentials::needs_password_prompt(profile.id)
        {
            return Some(SshPasswordRole::Target);
        }
        None
    }

    pub fn ssh_needs_password(profile: &Profile) -> bool {
        Self::ssh_password_need(profile, false, false).is_some()
    }

    fn push_failed(&mut self, profile: &Profile, message: String, cx: &mut Context<Self>) {
        let pane = PaneSession {
            id: Uuid::new_v4(),
            profile_id: Some(profile.id),
            auth_profile_id: None,
            session_password: None,
            session_jump_password: None,
            session_sudo_password: None,
            kind: profile.kind.clone(),
            label: profile.name.clone(),
            state: ConnectionState::Failed,
            status_message: message,
            terminal: None,
            pty_master: None,
            pty_killer: None,
            pty_writer: None,
            ssh_shutdown: None,
            ssh_sftp: None,
            ssh_transfer_target: None,
            ssh_forwards: None,
            local_auto_restarts_left: 0,
            _term_subscriptions: Vec::new(),
        };
        let tab = wrap_pane_as_tab(self.unique_tab_title(&profile.name), pane);
        let id = tab.id;
        self.tabs.push(tab);
        self.active = Some(id);
        cx.notify();
    }

    fn begin_ssh(
        &mut self,
        profile: &Profile,
        auth: SshAuthMaterial,
        jump: Option<SshJumpParams>,
        font_family: &str,
        initial_cwd: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if !matches!(profile.kind, ProfileKind::Ssh { .. }) {
            return;
        }

        let pane_id = Uuid::new_v4();
        let session_password = session_password_from_auth(&auth);
        let session_jump_password = session_jump_password_from(&jump);
        let pane = PaneSession {
            id: pane_id,
            profile_id: Some(profile.id),
            auth_profile_id: None,
            session_password,
            session_jump_password,
            session_sudo_password: None,
            kind: profile.kind.clone(),
            label: profile.name.clone(),
            state: ConnectionState::Connecting,
            status_message: profile.kind.ssh_connecting_status(),
            terminal: None,
            pty_master: None,
            pty_killer: None,
            pty_writer: None,
            ssh_shutdown: None,
            ssh_sftp: None,
            ssh_transfer_target: None,
            ssh_forwards: None,
            local_auto_restarts_left: 0,
            _term_subscriptions: Vec::new(),
        };
        let tab = wrap_pane_as_tab(self.unique_tab_title(&profile.name), pane);
        let tab_id = tab.id;
        self.tabs.push(tab);
        self.active = Some(tab_id);
        cx.notify();

        self.spawn_ssh_connect(
            tab_id,
            pane_id,
            profile,
            auth,
            jump,
            font_family,
            initial_cwd,
            true,
            cx,
        );
    }

    fn spawn_ssh_connect(
        &mut self,
        tab_id: Uuid,
        pane_id: Uuid,
        profile: &Profile,
        auth: SshAuthMaterial,
        jump: Option<SshJumpParams>,
        font_family: &str,
        initial_cwd: Option<String>,
        start_profile_forwards: bool,
        cx: &mut Context<Self>,
    ) {
        let auto_forwards: Vec<_> = if start_profile_forwards {
            profile
                .forwards
                .iter()
                .filter(|f| f.enabled)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        self.spawn_ssh_connect_kind(
            tab_id,
            pane_id,
            &profile.kind,
            auth,
            jump,
            auto_forwards,
            font_family,
            initial_cwd,
            cx,
        );
    }

    fn spawn_ssh_connect_kind(
        &mut self,
        tab_id: Uuid,
        pane_id: Uuid,
        kind: &ProfileKind,
        auth: SshAuthMaterial,
        jump: Option<SshJumpParams>,
        auto_forwards: Vec<crate::model::PortForwardRule>,
        font_family: &str,
        initial_cwd: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let ProfileKind::Ssh {
            host,
            port,
            user,
            docker_container,
            ..
        } = kind
        else {
            return;
        };

        let family = if font_family.trim().is_empty() {
            platform::monospace_font_family().to_string()
        } else {
            font_family.to_string()
        };
        let font_size = self.font_size;
        let show_line_numbers = self.show_line_numbers;
        let show_line_times = self.show_line_times;
        let ansi_palette = self.ansi_palette;
        let label = format!("{user}@{host}:{port}");
        let is_docker = kind.is_docker_ssh();
        let cd_after = initial_cwd.filter(|s| !s.trim().is_empty());
        let docker_query = docker_container
            .clone()
            .filter(|id| !id.trim().is_empty());
        let host_s = host.clone();
        let port_n = *port;
        let user_s = user.clone();

        let (tx, rx) = flume::bounded(1);
        let _ = thread::Builder::new()
            .name("loom-ssh-connect".into())
            .spawn(move || {
                let result = (|| -> anyhow::Result<(ssh::SshSessionHandles, Option<String>)> {
                    let mut docker_ref = None;
                    let remote_command = if let Some(ref query) = docker_query {
                        // Resolve name/id against live `docker ps` before exec.
                        let resolved = crate::session::docker::resolve_ssh_running(
                            query,
                            &host_s,
                            port_n,
                            &user_s,
                            auth.clone(),
                        )?;
                        docker_ref = Some(resolved.exec_ref.clone());
                        Some(crate::session::docker::exec_remote_command(&resolved.exec_ref))
                    } else {
                        None
                    };
                    let params = SshConnectParams {
                        host: host_s,
                        port: port_n,
                        user: user_s,
                        auth,
                        cols: 80,
                        rows: 24,
                        remote_command,
                        jump,
                    };
                    let handles = ssh::connect_blocking(params)?;
                    Ok((handles, docker_ref))
                })();
                let _ = tx.send(result);
            });

        cx.spawn(async move |this, cx| {
            let result = rx.recv_async().await;
            this.update(cx, |this, cx| {
                let Some(tab) = this.tabs.iter_mut().find(|t| t.id == tab_id) else {
                    return;
                };
                let Some(pane) = tab.panes.get_mut(&pane_id) else {
                    return;
                };
                match result {
                    Ok(Ok((handles, docker_ref))) => {
                        if let Some(ref_) = docker_ref {
                            if let ProfileKind::Ssh {
                                docker_container, ..
                            } = &mut pane.kind
                            {
                                *docker_container = Some(ref_);
                            }
                        }
                        let config = terminal_config(
                            font_size,
                            &family,
                            show_line_numbers,
                            show_line_times,
                            ansi_palette,
                        );
                        let resize = handles.resize.clone();
                        let terminal = cx.new(|cx| {
                            let mut view = TerminalView::new(handles.writer, handles.reader, config, cx)
                                .with_resize_callback(move |c, r| resize(c, r));
                            if is_docker {
                                view = view.with_docker_session();
                            }
                            view
                        });
                        let pty_writer = terminal.read(cx).share_stdin_writer();
                        let term_subs = wire_terminal_session(&terminal, None, cx);
                        if let Some(ref cwd) = cd_after {
                            let cmd = shell_cd_command(cwd);
                            terminal.update(cx, |view, cx| {
                                view.set_working_directory(
                                    Some(std::path::PathBuf::from(cwd)),
                                    cx,
                                );
                                view.paste_text(&cmd, cx);
                            });
                        }
                        pane.terminal = Some(terminal);
                        pane.pty_writer = Some(pty_writer);
                        pane._term_subscriptions = term_subs;
                        pane.ssh_shutdown = Some(handles.shutdown);
                        pane.ssh_sftp = Some(handles.sftp);
                        pane.ssh_transfer_target = Some(handles.transfer_target);
                        let forwards = handles.forwards;
                        for rule in &auto_forwards {
                            if let Err(err) = forwards.start(rule.clone(), false) {
                                eprintln!(
                                    "loom: start forward {}:{}: {err:#}",
                                    rule.bind_host, rule.bind_port
                                );
                            }
                        }
                        let changes = forwards.changes.clone();
                        pane.ssh_forwards = Some(forwards);
                        pane.state = ConnectionState::Connected;
                        pane.status_message = format!("ssh · {label}");
                        // Refresh UI when forward status changes (Error / dial hint).
                        cx.spawn(async move |this, cx| {
                            while changes.recv_async().await.is_ok() {
                                if this.update(cx, |_, cx| cx.notify()).is_err() {
                                    break;
                                }
                            }
                        })
                        .detach();
                    }
                    Ok(Err(err)) => {
                        pane.state = ConnectionState::Failed;
                        if let Some(mismatch) = err.downcast_ref::<HostKeyMismatch>() {
                            pane.status_message = format!(
                                "Host key changed for {} — confirm to trust",
                                mismatch.endpoint()
                            );
                            let mismatch = mismatch.clone();
                            let bus = this.app_bus.clone();
                            AppBus::emit(
                                &bus,
                                AppBusEvent::HostKeyChanged { pane_id, mismatch },
                                cx,
                            );
                        } else {
                            pane.status_message = format!("{err:#}");
                        }
                    }
                    Err(_) => {
                        pane.state = ConnectionState::Failed;
                        pane.status_message = "SSH connect cancelled".into();
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn spawn_local(
        &self,
        profile_id: Option<Uuid>,
        kind: &ProfileKind,
        label: &str,
        default_shell: Option<&str>,
        font_family: &str,
        store: &Entity<WorkspaceStore>,
        cwd_override: Option<std::path::PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<PaneSession> {
        let ProfileKind::Local {
            shell,
            cwd,
            args,
            ..
        } = kind
        else {
            anyhow::bail!("not a local profile");
        };

        let (shell_path, spawn_args, invalid_configured) =
            resolve_local_spawn(shell.as_deref(), args, default_shell)?;
        if let Some(bad) = invalid_configured.as_ref() {
            AppBus::emit(
                &self.app_bus,
                AppBusEvent::Toast(
                    format!("Shell \"{bad}\" not found — opened default instead").into(),
                ),
                cx,
            );
        }

        let (proxy_mode, proxy_url, proxy_no) = {
            let s = store.read(cx);
            (
                s.settings.local_proxy_mode,
                s.settings.local_proxy_url.clone(),
                s.settings.local_proxy_no_proxy.clone(),
            )
        };
        // Docker exec: never pass container OSC / profile cwd to docker.exe — on
        // Windows a Unix path like `/root` can make CreateProcess fail (split/dup).
        let spawn_cwd = if kind.is_docker_local() {
            None
        } else {
            cwd_override.as_deref().or(cwd.as_deref())
        };
        let pty = LocalPty::spawn(
            &shell_path,
            &spawn_args,
            spawn_cwd,
            proxy_mode,
            proxy_url.as_deref(),
            proxy_no.as_deref(),
        )?;
        Ok(self.pane_from_local_pty(
            profile_id,
            kind,
            label,
            font_family,
            &shell_path,
            pty,
            spawn_cwd.map(std::path::Path::to_path_buf),
            &spawn_args,
            window,
            cx,
        ))
    }

    /// Open a Local profile with argv (WSL, etc.): Connecting tab → background preflight+spawn.
    fn begin_local_async(
        &mut self,
        profile_id: Option<Uuid>,
        kind: &ProfileKind,
        label: &str,
        default_shell: Option<&str>,
        font_family: &str,
        store: &Entity<WorkspaceStore>,
        cwd_override: Option<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let pane_id = Uuid::new_v4();
        let status = if kind.is_wsl_local() {
            "starting WSL…".to_string()
        } else if kind.is_docker_local() {
            "starting Docker…".to_string()
        } else {
            "starting…".to_string()
        };
        let pane = PaneSession {
            id: pane_id,
            profile_id,
            auth_profile_id: None,
            session_password: None,
            session_jump_password: None,
            session_sudo_password: None,
            kind: kind.clone(),
            label: label.to_string(),
            state: ConnectionState::Connecting,
            status_message: status,
            terminal: None,
            pty_master: None,
            pty_killer: None,
            pty_writer: None,
            ssh_shutdown: None,
            ssh_sftp: None,
            ssh_transfer_target: None,
            ssh_forwards: None,
            local_auto_restarts_left: LOCAL_AUTO_RESTART_BUDGET,
            _term_subscriptions: Vec::new(),
        };
        let tab = wrap_pane_as_tab(self.unique_tab_title(label), pane);
        let tab_id = tab.id;
        self.tabs.push(tab);
        self.active = Some(tab_id);
        cx.notify();

        self.spawn_local_async_attach(
            tab_id,
            pane_id,
            kind.clone(),
            default_shell.map(str::to_string),
            font_family.to_string(),
            store,
            cwd_override,
            None,
            cx,
        );
    }

    fn spawn_local_async_attach(
        &mut self,
        tab_id: Uuid,
        pane_id: Uuid,
        kind: ProfileKind,
        default_shell: Option<String>,
        font_family: String,
        store: &Entity<WorkspaceStore>,
        cwd_override: Option<std::path::PathBuf>,
        post_cd: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let ProfileKind::Local {
            shell,
            cwd,
            args,
            ..
        } = kind.clone()
        else {
            return;
        };

        let (proxy_mode, proxy_url, proxy_no) = {
            let s = store.read(cx);
            (
                s.settings.local_proxy_mode,
                s.settings.local_proxy_url.clone(),
                s.settings.local_proxy_no_proxy.clone(),
            )
        };
        // Docker exec: ignore cwd_override (OSC/split) and profile cwd for the
        // host docker.exe process — container paths are not valid Windows CWDs.
        let spawn_cwd = if kind.is_docker_local() {
            None
        } else {
            cwd_override.or(cwd)
        };
        let font_size = self.font_size;
        let show_line_numbers = self.show_line_numbers;
        let show_line_times = self.show_line_times;
        let ansi_palette = self.ansi_palette;
        let label_for_status = kind.summary();
        let cwd_for_ui = spawn_cwd.clone();
        let is_docker = kind.is_docker_local();
        let cd_after = post_cd.filter(|s| !s.trim().is_empty());
        let store_for_persist = store.clone();

        let (tx, rx) = flume::bounded(1);
        let _ = thread::Builder::new()
            .name("loom-local-spawn".into())
            .spawn(move || {
                let result = (|| -> anyhow::Result<(LocalPty, Option<String>)> {
                    let (shell_path, mut spawn_args, _) =
                        resolve_local_spawn(shell.as_deref(), &args, default_shell.as_deref())?;
                    let docker_ref = if crate::session::docker::is_docker_executable(&shell_path) {
                        crate::session::docker::prepare_local_docker_exec(
                            &shell_path,
                            &mut spawn_args,
                        )?
                        .map(|r| r.exec_ref)
                    } else {
                        wsl::preflight_local_spawn(&shell_path, &spawn_args)?;
                        None
                    };
                    let pty = LocalPty::spawn(
                        &shell_path,
                        &spawn_args,
                        spawn_cwd.as_deref(),
                        proxy_mode,
                        proxy_url.as_deref(),
                        proxy_no.as_deref(),
                    )?;
                    Ok((pty, docker_ref))
                })();
                let _ = tx.send(result);
            });

        cx.spawn(async move |this, cx| {
            let result = rx.recv_async().await;
            this.update(cx, |this, cx| {
                let Some(tab) = this.tabs.iter_mut().find(|t| t.id == tab_id) else {
                    return;
                };
                let Some(pane) = tab.panes.get_mut(&pane_id) else {
                    return;
                };
                match result {
                    Ok(Ok((pty, docker_ref))) => {
                        if let Some(ref_) = docker_ref {
                            if let ProfileKind::Local { args, .. } = &mut pane.kind {
                                crate::session::docker::set_exec_container_ref(args, &ref_);
                            }
                            if let Some(pid) = pane.profile_id {
                                persist_bound_docker_ref(&store_for_persist, pid, &ref_, cx);
                            }
                        }
                        let family = if font_family.trim().is_empty() {
                            platform::monospace_font_family().to_string()
                        } else {
                            font_family
                        };
                        let config = terminal_config(
                            font_size,
                            &family,
                            show_line_numbers,
                            show_line_times,
                            ansi_palette,
                        );
                        let master = pty.master.clone();
                        let killer = pty.killer;
                        let resize = LocalPty::resize_callback(master.clone());
                        // Docker: do not seed terminal / status-bar cwd from host spawn path.
                        let working_dir = if is_docker {
                            None
                        } else {
                            cwd_for_ui.or_else(LocalPty::default_cwd)
                        };
                        let terminal = cx.new(|cx| {
                            let mut view = TerminalView::new(pty.writer, pty.reader, config, cx)
                                .with_resize_callback(resize)
                                .with_local_session();
                            if is_docker {
                                view = view.with_docker_session();
                            } else {
                                view = view.with_shell_pid(pty.shell_pid);
                            }
                            view
                        });
                        let pty_writer = terminal.read(cx).share_stdin_writer();
                        let term_subs = wire_terminal_session(&terminal, working_dir.clone(), cx);
                        if let Some(ref cwd) = cd_after {
                            let cmd = shell_cd_command(cwd);
                            terminal.update(cx, |view, cx| {
                                view.set_working_directory(
                                    Some(std::path::PathBuf::from(cwd)),
                                    cx,
                                );
                                view.paste_text(&cmd, cx);
                            });
                        }
                        if let ProfileKind::Local {
                            cwd: ref mut c, ..
                        } = pane.kind
                        {
                            *c = if let Some(ref cwd) = cd_after {
                                Some(std::path::PathBuf::from(cwd))
                            } else {
                                working_dir
                            };
                        }
                        pane.terminal = Some(terminal);
                        pane.pty_master = Some(master);
                        pane.pty_killer = Some(killer);
                        pane.pty_writer = Some(pty_writer);
                        pane._term_subscriptions = term_subs;
                        pane.state = ConnectionState::Connected;
                        pane.status_message = label_for_status;
                    }
                    Ok(Err(err)) => {
                        pane.state = ConnectionState::Failed;
                        pane.status_message = format!("{err:#}");
                    }
                    Err(_) => {
                        pane.state = ConnectionState::Failed;
                        pane.status_message = "Local spawn cancelled".into();
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn pane_from_local_pty(
        &self,
        profile_id: Option<Uuid>,
        kind: &ProfileKind,
        label: &str,
        font_family: &str,
        shell_path: &str,
        pty: LocalPty,
        spawn_cwd: Option<std::path::PathBuf>,
        spawn_args: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaneSession {
        let master = pty.master.clone();
        let killer = pty.killer;
        let resize = LocalPty::resize_callback(master.clone());
        let family = if font_family.trim().is_empty() {
            platform::monospace_font_family()
        } else {
            font_family
        };
        let config = terminal_config(
            self.font_size,
            family,
            self.show_line_numbers,
            self.show_line_times,
            self.ansi_palette,
        );
        let working_dir = if kind.is_docker_local() {
            None
        } else {
            spawn_cwd.or_else(LocalPty::default_cwd)
        };
        let terminal = cx.new(|cx| {
            let mut view = TerminalView::new(pty.writer, pty.reader, config, cx)
                .with_resize_callback(resize)
                .with_local_session();
            if kind.is_docker_local() {
                view = view.with_docker_session();
            } else {
                view = view.with_shell_pid(pty.shell_pid);
            }
            view
        });
        let pty_writer = terminal.read(cx).share_stdin_writer();
        let term_subs = wire_terminal_session(&terminal, working_dir.clone(), cx);
        terminal.read(cx).focus_handle().focus(window);

        let cwd_label = working_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| {
                if kind.is_docker_local() {
                    "container".into()
                } else {
                    ".".into()
                }
            });
        let shell_short = std::path::Path::new(shell_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(shell_path);
        let status = if spawn_args.is_empty() {
            format!("{shell_short} · {cwd_label}")
        } else {
            format!("{shell_short} {} · {cwd_label}", spawn_args.join(" "))
        };

        let mut kind = kind.clone();
        if let ProfileKind::Local {
            cwd: ref mut c, ..
        } = kind
        {
            *c = working_dir;
        }

        PaneSession {
            id: Uuid::new_v4(),
            profile_id,
            auth_profile_id: None,
            session_password: None,
            session_jump_password: None,
            session_sudo_password: None,
            kind,
            label: label.to_string(),
            state: ConnectionState::Connected,
            status_message: status,
            terminal: Some(terminal),
            pty_master: Some(master),
            pty_killer: Some(killer),
            pty_writer: Some(pty_writer),
            ssh_shutdown: None,
            ssh_sftp: None,
            ssh_transfer_target: None,
            ssh_forwards: None,
            local_auto_restarts_left: LOCAL_AUTO_RESTART_BUDGET,
            _term_subscriptions: term_subs,
        }
    }

    pub fn split_focused(
        &mut self,
        direction: SplitDirection,
        store: &Entity<WorkspaceStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SessionOpResult {
        let Some(focused) = self.active_tab().map(|t| t.focused) else {
            return SessionOpResult::Done;
        };
        self.split_pane(focused, direction, store, window, cx)
    }

    pub fn split_pane(
        &mut self,
        pane_id: Uuid,
        direction: SplitDirection,
        store: &Entity<WorkspaceStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SessionOpResult {
        self.split_pane_inner(pane_id, direction, store, None, None, window, cx)
    }

    pub fn split_pane_with_password(
        &mut self,
        pane_id: Uuid,
        direction: SplitDirection,
        password: String,
        role: SshPasswordRole,
        store: &Entity<WorkspaceStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SessionOpResult {
        let (target, jump) = match role {
            SshPasswordRole::Target => (Some(password), None),
            SshPasswordRole::Jump => (None, Some(password)),
        };
        self.split_pane_with_overrides(pane_id, direction, target, jump, store, window, cx)
    }

    pub fn split_pane_with_overrides(
        &mut self,
        pane_id: Uuid,
        direction: SplitDirection,
        target_password: Option<String>,
        jump_password: Option<String>,
        store: &Entity<WorkspaceStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SessionOpResult {
        self.split_pane_inner(
            pane_id,
            direction,
            store,
            target_password,
            jump_password,
            window,
            cx,
        )
    }

    fn split_pane_inner(
        &mut self,
        pane_id: Uuid,
        direction: SplitDirection,
        store: &Entity<WorkspaceStore>,
        password: Option<String>,
        jump_password: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SessionOpResult {
        let Some(tab_idx) = self
            .tabs
            .iter()
            .position(|t| t.panes.contains_key(&pane_id))
        else {
            return SessionOpResult::Done;
        };
        let tab_id = self.tabs[tab_idx].id;
        self.active = Some(tab_id);
        self.tabs[tab_idx].focused = pane_id;
        let Some(source) = self.tabs[tab_idx].panes.get(&pane_id).map(|p| {
            (
                p.kind.clone(),
                p.label.clone(),
                p.credentials_profile_id(),
                p.session_password.clone(),
                p.session_jump_password.clone(),
                p.session_sudo_password.clone(),
                p.ssh_forwards.clone(),
                p.terminal
                    .as_ref()
                    .and_then(|t| t.read(cx).working_directory()),
            )
        }) else {
            return SessionOpResult::Done;
        };
        let (
            kind,
            label,
            auth_profile_id,
            source_password,
            source_jump_password,
            source_sudo_password,
            source_forwards,
            live_cwd,
        ) = source;

        let (default_shell, font_family) = {
            let s = store.read(cx);
            (s.settings.default_shell.clone(), s.settings.font_family.clone())
        };

        match &kind {
            ProfileKind::Local { .. } => {
                match self.spawn_local(
                    None,
                    &kind,
                    &label,
                    default_shell.as_deref(),
                    &font_family,
                    store,
                    live_cwd,
                    window,
                    cx,
                ) {
                    Ok(pane) => {
                        let new_id = pane.id;
                        let tab = &mut self.tabs[tab_idx];
                        tab.panes.insert(new_id, pane);
                        if tab.layout.split(pane_id, direction, new_id) {
                            tab.focused = new_id;
                        } else if let Some(mut orphan) = tab.panes.remove(&new_id) {
                            teardown_pane_io(&mut orphan);
                            drop(orphan.terminal);
                        }
                        cx.notify();
                    }
                    Err(err) => {
                        // Do not mark the source pane Failed — only report on status.
                        if let Some(pane) = self.tabs[tab_idx].panes.get_mut(&pane_id) {
                            pane.status_message = format!("split failed: {err:#}");
                        }
                        cx.notify();
                    }
                }
                SessionOpResult::Done
            }
            ProfileKind::Ssh { .. } => {
                let auto_forwards =
                    collect_auto_forwards(store, auth_profile_id, source_forwards.as_ref(), cx);
                let pseudo = Profile {
                    id: auth_profile_id.unwrap_or_else(Uuid::nil),
                    name: label.clone(),
                    kind: kind.clone(),
                    forwards: Vec::new(),
                    layout: None,
                    panes: None,
                };
                // override → source session_password → keyring
                let effective_password = password.or(source_password);
                let effective_jump = jump_password.or(source_jump_password);
                match (
                    resolve_ssh_auth(&pseudo, effective_password),
                    resolve_jump_params(&pseudo, effective_jump),
                ) {
                    (Ok(Some(auth)), Ok(jump))
                        if !(pseudo.kind.ssh_jump().is_some() && jump.is_none()) =>
                    {
                        let new_id = Uuid::new_v4();
                        let pane = PaneSession {
                            id: new_id,
                            profile_id: None,
                            // Keep Bound credentials so password SSH split/reconnect still works.
                            auth_profile_id,
                            session_password: session_password_from_auth(&auth),
                            session_jump_password: session_jump_password_from(&jump),
                            session_sudo_password: source_sudo_password.clone(),
                            kind: kind.clone(),
                            label: label.clone(),
                            state: ConnectionState::Connecting,
                            status_message: kind.ssh_connecting_status(),
                            terminal: None,
                            pty_master: None,
                            pty_killer: None,
                            pty_writer: None,
                            ssh_shutdown: None,
                            ssh_sftp: None,
                            ssh_transfer_target: None,
                            ssh_forwards: None,
                            local_auto_restarts_left: 0,
                            _term_subscriptions: Vec::new(),
                        };
                        let tab = &mut self.tabs[tab_idx];
                        tab.panes.insert(new_id, pane);
                        if tab.layout.split(pane_id, direction, new_id) {
                            tab.focused = new_id;
                            cx.notify();
                            self.spawn_ssh_connect_kind(
                                tab_id,
                                new_id,
                                &kind,
                                auth,
                                jump,
                                auto_forwards,
                                &font_family,
                                None,
                                cx,
                            );
                        } else {
                            // Target leaf missing from layout — don't leave an orphan pane.
                            tab.panes.remove(&new_id);
                        }
                        SessionOpResult::Done
                    }
                    (Ok(None), _) => {
                        if let Some(pid) = auth_profile_id {
                            SessionOpResult::NeedsPassword {
                                profile_id: pid,
                                title: label,
                                role: SshPasswordRole::Target,
                            }
                        } else {
                            AppBus::emit(
                                &self.app_bus,
                                AppBusEvent::Toast(
                                    "Split needs a saved SSH password — open from sidebar or Save As… first"
                                        .into(),
                                ),
                                cx,
                            );
                            SessionOpResult::Done
                        }
                    }
                    (Ok(Some(_)), Ok(None)) if pseudo.kind.ssh_jump().is_some() => {
                        if let Some(pid) = auth_profile_id {
                            SessionOpResult::NeedsPassword {
                                profile_id: pid,
                                title: label,
                                role: SshPasswordRole::Jump,
                            }
                        } else {
                            AppBus::emit(
                                &self.app_bus,
                                AppBusEvent::Toast(
                                    "Split needs a saved jump password — open from sidebar or Save As… first"
                                        .into(),
                                ),
                                cx,
                            );
                            SessionOpResult::Done
                        }
                    }
                    (Err(err), _) | (_, Err(err)) => {
                        if let Some(pane) = self.tabs[tab_idx].panes.get_mut(&pane_id) {
                            pane.status_message = format!("split failed: {err:#}");
                        }
                        cx.notify();
                        SessionOpResult::Done
                    }
                    _ => SessionOpResult::Done,
                }
            }
        }
    }

    pub fn activate_pane_in_direction(
        &mut self,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let focused = tab.focused;
        let Some(next) = tab.layout.adjacent_leaf(focused, direction) else {
            return;
        };
        self.focus_pane(next, window, cx);
    }

    pub fn focus_pane(&mut self, pane_id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        if !tab.panes.contains_key(&pane_id) {
            return;
        }
        tab.focused = pane_id;
        if tab.zoomed.is_some() {
            tab.zoomed = Some(pane_id);
        }
        if let Some(term) = tab.panes.get(&pane_id).and_then(|p| p.terminal.as_ref()) {
            term.read(cx).focus_handle().focus(window);
        }
        cx.notify();
    }

    pub fn set_split_ratio(&mut self, split_id: Uuid, ratio: f32, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        if tab.layout.set_ratio(split_id, ratio) {
            cx.notify();
        }
    }

    pub fn emit_reconnect_pane(&self, pane_id: Uuid, cx: &mut Context<Self>) {
        AppBus::emit(
            &self.app_bus,
            AppBusEvent::ReconnectPane { pane_id },
            cx,
        );
    }

    pub fn reconnect(
        &mut self,
        tab_id: Uuid,
        store: &Entity<WorkspaceStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reconnect_inner(tab_id, None, store, None, None, Some(window), cx);
    }

    /// SSH password reconnect (no Window required — used after modal submit).
    pub fn reconnect_with_password(
        &mut self,
        tab_id: Uuid,
        password: String,
        role: SshPasswordRole,
        store: &Entity<WorkspaceStore>,
        cx: &mut Context<Self>,
    ) {
        let (target, jump) = match role {
            SshPasswordRole::Target => (Some(password), None),
            SshPasswordRole::Jump => (None, Some(password)),
        };
        self.reconnect_with_overrides(tab_id, None, target, jump, store, cx);
    }

    pub fn reconnect_with_overrides(
        &mut self,
        tab_id: Uuid,
        only_pane: Option<Uuid>,
        target_password: Option<String>,
        jump_password: Option<String>,
        store: &Entity<WorkspaceStore>,
        cx: &mut Context<Self>,
    ) {
        self.reconnect_inner(
            tab_id,
            only_pane,
            store,
            target_password,
            jump_password,
            None,
            cx,
        );
    }

    /// Reconnect a single pane (empty / Failed split placeholder).
    pub fn reconnect_pane(
        &mut self,
        pane_id: Uuid,
        store: &Entity<WorkspaceStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_id) = self
            .tabs
            .iter()
            .find(|t| t.panes.contains_key(&pane_id))
            .map(|t| t.id)
        else {
            return;
        };
        self.reconnect_inner(tab_id, Some(pane_id), store, None, None, Some(window), cx);
    }

    pub fn reconnect_pane_with_password(
        &mut self,
        pane_id: Uuid,
        password: String,
        role: SshPasswordRole,
        store: &Entity<WorkspaceStore>,
        cx: &mut Context<Self>,
    ) {
        let (target, jump) = match role {
            SshPasswordRole::Target => (Some(password), None),
            SshPasswordRole::Jump => (None, Some(password)),
        };
        self.reconnect_pane_with_overrides(pane_id, target, jump, store, cx);
    }

    pub fn reconnect_pane_with_overrides(
        &mut self,
        pane_id: Uuid,
        target_password: Option<String>,
        jump_password: Option<String>,
        store: &Entity<WorkspaceStore>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_id) = self
            .tabs
            .iter()
            .find(|t| t.panes.contains_key(&pane_id))
            .map(|t| t.id)
        else {
            return;
        };
        self.reconnect_with_overrides(
            tab_id,
            Some(pane_id),
            target_password,
            jump_password,
            store,
            cx,
        );
    }

    /// Profile for a pane (Bound), used by password reconnect UI.
    pub fn profile_id_for_pane(&self, pane_id: Uuid) -> Option<Uuid> {
        self.tabs
            .iter()
            .find_map(|t| t.panes.get(&pane_id).and_then(|p| p.credentials_profile_id()))
    }

    fn reconnect_inner(
        &mut self,
        tab_id: Uuid,
        only_pane: Option<Uuid>,
        store: &Entity<WorkspaceStore>,
        password: Option<String>,
        jump_password: Option<String>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let _ = window; // retained for call-site symmetry / future focus restore
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        let pane_ids: Vec<Uuid> = match only_pane {
            Some(pid) if self.tabs[idx].panes.contains_key(&pid) => vec![pid],
            Some(_) => return,
            None => self.tabs[idx].panes.keys().copied().collect(),
        };
        if pane_ids.is_empty() {
            return;
        }

        let (default_shell, font_family) = {
            let s = store.read(cx);
            (s.settings.default_shell.clone(), s.settings.font_family.clone())
        };

        for pane_id in pane_ids {
            let Some((
                profile_id,
                auth_profile_id,
                session_password,
                session_jump_password,
                kind_snap,
                label_snap,
            )) = self.tabs[idx].panes.get(&pane_id).map(|p| {
                (
                    p.profile_id,
                    p.credentials_profile_id(),
                    p.session_password.clone(),
                    p.session_jump_password.clone(),
                    p.kind.clone(),
                    p.label.clone(),
                )
            }) else {
                continue;
            };

            // Prefer live Profile fields when Bound; otherwise use pane snapshot.
            let kind = auth_profile_id
                .and_then(|pid| {
                    store
                        .read(cx)
                        .workspace
                        .find_profile(pid)
                        .map(|p| p.kind.clone())
                })
                .unwrap_or(kind_snap);
            let label = auth_profile_id
                .and_then(|pid| {
                    store
                        .read(cx)
                        .workspace
                        .find_profile(pid)
                        .map(|p| p.name.clone())
                })
                .unwrap_or(label_snap);

            if let Some(pane) = self.tabs[idx].panes.get_mut(&pane_id) {
                // Manual reconnect after Failed restores auto-restart budget; silent
                // SessionEnded restart leaves Connecting and keeps the decremented count.
                if pane.kind.is_local()
                    && matches!(
                        pane.state,
                        ConnectionState::Failed | ConnectionState::Disconnected
                    )
                {
                    pane.local_auto_restarts_left = LOCAL_AUTO_RESTART_BUDGET;
                }
                teardown_pane_io(pane);
                drop(pane.terminal.take());
                pane.kind = kind.clone();
                pane.label = label.clone();
            }

            match &kind {
                ProfileKind::Local { .. } => {
                    if let Some(pane) = self.tabs[idx].panes.get_mut(&pane_id) {
                        pane.state = ConnectionState::Connecting;
                        pane.status_message = if kind.is_wsl_local() {
                            "reconnecting WSL…".into()
                        } else if kind.is_docker_local() {
                            "reconnecting Docker…".into()
                        } else {
                            "reconnecting…".into()
                        };
                    }
                    // Always async so SessionEnded auto-restart works without a Window,
                    // and so we keep the same PaneSession (auto-restart budget intact).
                    self.spawn_local_async_attach(
                        tab_id,
                        pane_id,
                        kind.clone(),
                        default_shell.clone(),
                        font_family.clone(),
                        store,
                        None,
                        None,
                        cx,
                    );
                }
                ProfileKind::Ssh { .. } => {
                    let auto_forwards: Vec<_> = auth_profile_id
                        .and_then(|pid| {
                            store.read(cx).workspace.find_profile(pid).map(|p| {
                                p.forwards
                                    .iter()
                                    .filter(|f| f.enabled)
                                    .cloned()
                                    .collect::<Vec<_>>()
                            })
                        })
                        .unwrap_or_default();
                    let pseudo = Profile {
                        id: auth_profile_id.unwrap_or_else(Uuid::nil),
                        name: label.clone(),
                        kind: kind.clone(),
                        forwards: Vec::new(),
                        layout: None,
                        panes: None,
                    };
                    let effective_password = password.clone().or(session_password);
                    let effective_jump =
                        jump_password.clone().or(session_jump_password.clone());
                    match (
                        resolve_ssh_auth(&pseudo, effective_password),
                        resolve_jump_params(&pseudo, effective_jump),
                    ) {
                        (Ok(Some(auth)), Ok(jump))
                            if !(pseudo.kind.ssh_jump().is_some() && jump.is_none()) =>
                        {
                            if let Some(pane) = self.tabs[idx].panes.get_mut(&pane_id) {
                                pane.profile_id = profile_id;
                                pane.auth_profile_id =
                                    auth_profile_id.filter(|_| profile_id.is_none());
                                pane.session_password = session_password_from_auth(&auth);
                                pane.session_jump_password =
                                    session_jump_password_from(&jump);
                                pane.state = ConnectionState::Connecting;
                                pane.status_message = kind.ssh_connecting_status();
                            }
                            self.spawn_ssh_connect_kind(
                                tab_id,
                                pane_id,
                                &kind,
                                auth,
                                jump,
                                auto_forwards,
                                &font_family,
                                None,
                                cx,
                            );
                        }
                        (Ok(None), _) => {
                            if let Some(pane) = self.tabs[idx].panes.get_mut(&pane_id) {
                                pane.state = ConnectionState::Failed;
                                pane.status_message = "password required".into();
                            }
                        }
                        (Ok(Some(_)), Ok(None)) if pseudo.kind.ssh_jump().is_some() => {
                            if let Some(pane) = self.tabs[idx].panes.get_mut(&pane_id) {
                                pane.state = ConnectionState::Failed;
                                pane.status_message = "jump password required".into();
                            }
                        }
                        (Err(err), _) | (_, Err(err)) => {
                            if let Some(pane) = self.tabs[idx].panes.get_mut(&pane_id) {
                                pane.state = ConnectionState::Failed;
                                pane.status_message = format!("{err:#}");
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        cx.notify();
    }

    fn on_pane_session_ended(&mut self, pane_id: Uuid, cx: &mut Context<Self>) {
        let Some(pane) = self
            .tabs
            .iter_mut()
            .find_map(|t| t.panes.get_mut(&pane_id))
        else {
            return;
        };
        // Already reconnecting / failed — don't clobber a newer Connecting state.
        if matches!(
            pane.state,
            ConnectionState::Connecting | ConnectionState::Failed | ConnectionState::Disconnected
        ) {
            // Still drop IO if a late Exit races with reconnect teardown.
            if pane.ssh_sftp.is_some()
                || pane.ssh_forwards.is_some()
                || pane.ssh_shutdown.is_some()
                || pane.pty_master.is_some()
                || pane.pty_writer.is_some()
            {
                let master = pane.pty_master.take();
                let killer = pane.pty_killer.take();
                let writer = pane.pty_writer.take();
                drop(pane.ssh_forwards.take());
                drop(pane.ssh_sftp.take());
                drop(pane.ssh_transfer_target.take());
                if let Some(tx) = pane.ssh_shutdown.take() {
                    let _ = tx.send(());
                }
                teardown_pty(killer, master, writer);
            }
            cx.notify();
            return;
        }

        let is_docker_local = pane.kind.is_docker_local();
        let is_docker_ssh = pane.kind.is_docker_ssh();
        let docker_container = if is_docker_local {
            match &pane.kind {
                ProfileKind::Local { args, .. } => crate::session::docker::container_id_from_args(args)
                    .map(str::to_string),
                _ => None,
            }
        } else {
            None
        };

        let is_local = pane.kind.is_local();
        let can_auto = is_local && !is_docker_local && pane.local_auto_restarts_left > 0;
        let can_auto_docker = is_docker_local
            && pane.local_auto_restarts_left > 0
            && docker_container.is_some();
        if can_auto {
            pane.local_auto_restarts_left -= 1;
        }

        let master = pane.pty_master.take();
        let killer = pane.pty_killer.take();
        let writer = pane.pty_writer.take();
        drop(pane.ssh_forwards.take());
        drop(pane.ssh_sftp.take());
        drop(pane.ssh_transfer_target.take());
        if let Some(tx) = pane.ssh_shutdown.take() {
            let _ = tx.send(());
        }
        teardown_pty(killer, master, writer);

        if can_auto_docker {
            let container_id = docker_container.expect("checked above");
            pane.local_auto_restarts_left =
                pane.local_auto_restarts_left.saturating_sub(1);
            pane.state = ConnectionState::Connecting;
            pane.status_message = "checking container…".into();
            // Keep last terminal output until we know whether to re-exec.
            cx.spawn(async move |this, cx| {
                let resolved = cx
                    .background_spawn(async move {
                        crate::session::docker::resolve_local_running(&container_id).ok()
                    })
                    .await;
                this.update(cx, |this, cx| {
                    let Some(pane) = this
                        .tabs
                        .iter_mut()
                        .find_map(|t| t.panes.get_mut(&pane_id))
                    else {
                        return;
                    };
                    if !matches!(pane.state, ConnectionState::Connecting) {
                        return;
                    }
                    if let Some(resolved) = resolved {
                        if let ProfileKind::Local { args, .. } = &mut pane.kind {
                            crate::session::docker::set_exec_container_ref(
                                args,
                                &resolved.exec_ref,
                            );
                        }
                        drop(pane.terminal.take());
                        pane.status_message = "reconnecting Docker…".into();
                        AppBus::emit(
                            &this.app_bus,
                            AppBusEvent::ReconnectPane { pane_id },
                            cx,
                        );
                    } else {
                        pane.state = ConnectionState::Failed;
                        pane.status_message =
                            "container stopped — use Reconnect in the status bar".into();
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
            cx.notify();
            return;
        }

        if can_auto {
            // Match Windows Terminal / VS Code "restart on exit": respawn silently.
            drop(pane.terminal.take());
            pane.state = ConnectionState::Connecting;
            pane.status_message = if pane.kind.is_wsl_local() {
                "restarting WSL…".into()
            } else {
                "restarting shell…".into()
            };
            AppBus::emit(
                &self.app_bus,
                AppBusEvent::ReconnectPane { pane_id },
                cx,
            );
            cx.notify();
            return;
        }

        pane.state = ConnectionState::Failed;
        pane.status_message = if is_docker_local || is_docker_ssh {
            "container session ended — use Reconnect in the status bar".into()
        } else if is_local {
            "shell exited — use Reconnect in the status bar".into()
        } else {
            "disconnected — use Reconnect in the status bar".into()
        };
        // Keep `terminal` so the last output and end-of-session banner remain visible.
        cx.notify();
    }

    pub fn close_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active) = self.active else {
            return;
        };
        let Some(tab) = self.tabs.iter().find(|t| t.id == active) else {
            return;
        };
        let pane_id = tab.focused;
        self.close_pane(pane_id, Some(window), cx);
    }

    fn pane_id_for_terminal(&self, term: &Entity<TerminalView>) -> Option<Uuid> {
        for tab in &self.tabs {
            for (id, pane) in &tab.panes {
                if pane
                    .terminal
                    .as_ref()
                    .is_some_and(|t| t.entity_id() == term.entity_id())
                {
                    return Some(*id);
                }
            }
        }
        None
    }

    fn focus_pane_id(&mut self, pane_id: Uuid, cx: &mut Context<Self>) {
        for tab in &mut self.tabs {
            if tab.panes.contains_key(&pane_id) {
                tab.focused = pane_id;
                // While zoomed, follow focus so the visible pane matches.
                if tab.zoomed.is_some() {
                    tab.zoomed = Some(pane_id);
                }
                self.active = Some(tab.id);
                cx.notify();
                return;
            }
        }
    }

    /// Toggle Zed-style zoom: focused pane fills the tab; layout tree stays intact.
    pub fn toggle_zoom_focused(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        if tab.layout.leaf_count() <= 1 {
            tab.zoomed = None;
            cx.notify();
            return;
        }
        if tab.zoomed == Some(tab.focused) {
            tab.zoomed = None;
        } else {
            tab.zoomed = Some(tab.focused);
        }
        cx.notify();
    }

    pub fn active_zoomed(&self) -> bool {
        self.active_tab()
            .is_some_and(|t| t.zoomed.is_some() && t.layout.leaf_count() > 1)
    }

    pub fn can_zoom_active(&self) -> bool {
        self.active_tab()
            .is_some_and(|t| t.layout.leaf_count() > 1 || t.zoomed.is_some())
    }

    /// Close a specific pane (or its tab when it is the last pane).
    pub fn close_pane(
        &mut self,
        pane_id: Uuid,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_idx) = self
            .tabs
            .iter()
            .position(|t| t.panes.contains_key(&pane_id))
        else {
            return;
        };
        let tab_id = self.tabs[tab_idx].id;
        self.tabs[tab_idx].focused = pane_id;
        match self.tabs[tab_idx].layout.remove_leaf(pane_id) {
            RemoveResult::RemovedRoot => {
                self.close_tab(tab_id, cx);
            }
            RemoveResult::Collapsed { focus } => {
                if let Some(mut pane) = self.tabs[tab_idx].panes.remove(&pane_id) {
                    teardown_pane_io(&mut pane);
                    drop(pane.terminal);
                }
                self.tabs[tab_idx].focused = focus;
                // Drop zoom if the zoomed leaf is gone or only one pane remains.
                let clear_zoom = self.tabs[tab_idx].zoomed == Some(pane_id)
                    || self.tabs[tab_idx].layout.leaf_count() <= 1;
                if clear_zoom {
                    self.tabs[tab_idx].zoomed = None;
                }
                if let Some(window) = window {
                    if let Some(term) = self.tabs[tab_idx]
                        .panes
                        .get(&focus)
                        .and_then(|p| p.terminal.as_ref())
                    {
                        term.read(cx).focus_handle().focus(window);
                    }
                }
                cx.notify();
            }
            RemoveResult::NotFound => {}
        }
    }

    /// Close the focused pane (or the whole tab when it is the last pane).
    pub fn close_focused_pane(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let Some(active) = self.active else {
            return;
        };
        let Some(tab) = self.tabs.iter().find(|t| t.id == active) else {
            return;
        };
        let pane_id = tab.focused;
        self.close_pane(pane_id, window, cx);
    }

    pub fn close_tab(&mut self, id: Uuid, cx: &mut Context<Self>) {
        let Some(pos) = self.tabs.iter().position(|t| t.id == id) else {
            return;
        };
        let mut tab = self.tabs.remove(pos);
        teardown_tab_io(&mut tab);

        self.active = if self.tabs.is_empty() {
            None
        } else {
            Some(self.tabs[pos.min(self.tabs.len() - 1)].id)
        };
        cx.notify();
    }

    /// Close every tab except `keep`, tearing down PTY/SSH/SFTP for each.
    pub fn close_other_tabs(&mut self, keep: Uuid, cx: &mut Context<Self>) {
        let ids: Vec<Uuid> = self
            .tabs
            .iter()
            .map(|t| t.id)
            .filter(|&id| id != keep)
            .collect();
        for id in ids {
            self.close_tab(id, cx);
        }
        if self.tabs.iter().any(|t| t.id == keep) {
            self.active = Some(keep);
        }
        cx.notify();
    }

    /// Close tabs to the left of `id` (lower indices).
    pub fn close_tabs_to_left(&mut self, id: Uuid, cx: &mut Context<Self>) {
        let Some(pos) = self.tabs.iter().position(|t| t.id == id) else {
            return;
        };
        let ids: Vec<Uuid> = self.tabs[..pos].iter().map(|t| t.id).collect();
        for tid in ids {
            self.close_tab(tid, cx);
        }
        if self.tabs.iter().any(|t| t.id == id) {
            self.active = Some(id);
        }
        cx.notify();
    }

    /// Close tabs to the right of `id` (higher indices).
    pub fn close_tabs_to_right(&mut self, id: Uuid, cx: &mut Context<Self>) {
        let Some(pos) = self.tabs.iter().position(|t| t.id == id) else {
            return;
        };
        let ids: Vec<Uuid> = self.tabs[pos + 1..].iter().map(|t| t.id).collect();
        for tid in ids {
            self.close_tab(tid, cx);
        }
        if self.tabs.iter().any(|t| t.id == id) {
            self.active = Some(id);
        }
        cx.notify();
    }

    /// Close all tabs and release session resources.
    pub fn close_all_tabs(&mut self, cx: &mut Context<Self>) {
        self.teardown_all();
        cx.notify();
    }

    /// Profile id for the tab (Bound). Prefer focused pane, else any Bound leaf.
    pub fn profile_id_for_tab(&self, tab_id: Uuid) -> Option<Uuid> {
        self.tabs.iter().find(|t| t.id == tab_id)?.bound_profile_id()
    }

    /// Prefer `base`, then `base (2)`, `base (3)`, … so duplicate tabs stay distinguishable.
    fn unique_tab_title(&self, base: &str) -> String {
        if !self.tabs.iter().any(|t| t.title == base) {
            return base.to_string();
        }
        let mut n = 2u32;
        loop {
            let candidate = format!("{base} ({n})");
            if !self.tabs.iter().any(|t| t.title == candidate) {
                return candidate;
            }
            n = n.saturating_add(1);
            if n > 10_000 {
                return format!("{base} ({})", Uuid::new_v4());
            }
        }
    }

    pub fn teardown_all(&mut self) {
        let mut tabs = std::mem::take(&mut self.tabs);
        self.active = None;
        for mut tab in tabs.drain(..) {
            teardown_tab_io(&mut tab);
        }
    }

    pub fn select_tab(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        self.active = Some(id);
        if let Some(tab) = self.tabs.iter().find(|t| t.id == id) {
            if let Some(term) = tab.focused_pane().and_then(|p| p.terminal.as_ref()) {
                term.read(cx).focus_handle().focus(window);
            }
        }
        cx.notify();
    }

    pub fn next_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.is_empty() {
            return;
        }
        let i = self.active_index();
        let next = (i + 1) % self.tabs.len();
        let id = self.tabs[next].id;
        self.select_tab(id, window, cx);
    }

    pub fn prev_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.is_empty() {
            return;
        }
        let i = self.active_index();
        let prev = if i == 0 { self.tabs.len() - 1 } else { i - 1 };
        let id = self.tabs[prev].id;
        self.select_tab(id, window, cx);
    }

    pub fn duplicate_active(
        &mut self,
        store: &Entity<WorkspaceStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SessionOpResult {
        self.duplicate_active_ephemeral(store, None, None, window, cx)
    }

    pub fn duplicate_active_with_password(
        &mut self,
        password: String,
        role: SshPasswordRole,
        store: &Entity<WorkspaceStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SessionOpResult {
        let (target, jump) = match role {
            SshPasswordRole::Target => (Some(password), None),
            SshPasswordRole::Jump => (None, Some(password)),
        };
        self.duplicate_active_ephemeral(store, target, jump, window, cx)
    }

    pub fn begin_rename_active(&mut self, _cx: &mut Context<Self>) -> Option<String> {
        let active = self.active?;
        self.tabs
            .iter()
            .find(|t| t.id == active)
            .map(|t| t.title.clone())
    }

    pub fn apply_rename_active(&mut self, title: String, cx: &mut Context<Self>) {
        let Some(active) = self.active else {
            return;
        };
        self.rename_tab(active, title, cx);
    }

    pub fn rename_tab(&mut self, tab_id: Uuid, title: String, cx: &mut Context<Self>) {
        let name = title.trim();
        if name.is_empty() {
            return;
        }
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
            tab.title = name.to_string();
            cx.notify();
        }
    }

    pub fn tab_title(&self, tab_id: Uuid) -> Option<String> {
        self.tabs
            .iter()
            .find(|t| t.id == tab_id)
            .map(|t| t.title.clone())
    }

    pub fn set_font_size(&mut self, size: f32, cx: &mut Context<Self>) {
        self.font_size = size.clamp(8.0, 32.0);
        for tab in &self.tabs {
            for pane in tab.panes.values() {
                if let Some(term) = &pane.terminal {
                    term.update(cx, |terminal, cx| {
                        let mut config = terminal.config().clone();
                        config.font_size = px(self.font_size);
                        terminal.update_config(config, cx);
                    });
                }
            }
        }
        cx.notify();
    }

    pub fn set_show_line_numbers(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.show_line_numbers = enabled;
        for tab in &self.tabs {
            for pane in tab.panes.values() {
                if let Some(term) = &pane.terminal {
                    term.update(cx, |terminal, cx| {
                        let mut config = terminal.config().clone();
                        config.show_line_numbers = enabled;
                        terminal.update_config(config, cx);
                    });
                }
            }
        }
        cx.notify();
    }

    pub fn set_show_line_times(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.show_line_times = enabled;
        for tab in &self.tabs {
            for pane in tab.panes.values() {
                if let Some(term) = &pane.terminal {
                    term.update(cx, |terminal, cx| {
                        let mut config = terminal.config().clone();
                        config.show_line_times = enabled;
                        terminal.update_config(config, cx);
                    });
                }
            }
        }
        cx.notify();
    }

    pub fn set_ansi_palette(&mut self, palette: AnsiPalette, cx: &mut Context<Self>) {
        self.ansi_palette = palette;
        for tab in &self.tabs {
            for pane in tab.panes.values() {
                if let Some(term) = &pane.terminal {
                    term.update(cx, |terminal, cx| {
                        let mut config = terminal.config().clone();
                        config.colors = ansi_color_palette(palette);
                        terminal.update_config(config, cx);
                    });
                }
            }
        }
        cx.notify();
    }

    /// Capture Bound tab for explicit **Save** (`docs/PROFILE_TAB_LAYOUT.md`).
    /// Tab must have a Bound profile (focused may be Ephemeral after Split).
    /// Refreshes Local cwd via `process_cwd` (not on quit).

    pub fn capture_tab_for_profile_save(
        &mut self,
        tab_id: Uuid,
        cx: &mut Context<Self>,
    ) -> Option<TabSaveCapture> {
        let tab = self.tabs.iter_mut().find(|t| t.id == tab_id)?;
        let profile_id = tab.bound_profile_id()?;
        let leaf_ids = tab.layout.leaf_ids();
        if leaf_ids.is_empty() {
            return None;
        }

        let mut pane_snaps = Vec::with_capacity(leaf_ids.len());
        for id in &leaf_ids {
            let pane = tab.panes.get_mut(id)?;
            let cwd = pane_cwd_for_save(pane, cx);
            if let Some(ref path) = cwd {
                match &mut pane.kind {
                    ProfileKind::Local { cwd: stored, .. } => {
                        *stored = Some(std::path::PathBuf::from(path));
                    }
                    ProfileKind::Ssh { cwd: stored, .. } => {
                        *stored = Some(path.clone());
                    }
                }
            }
            pane_snaps.push(PaneSnapshot { cwd });
        }

        if leaf_ids.len() == 1 {
            // Match pre-layout Save: no known cwd → fail capture (do not clear profile cwd).
            let cwd = pane_snaps[0].cwd.clone().filter(|s| !s.trim().is_empty())?;
            return Some(TabSaveCapture::CommonCwd {
                profile_id,
                cwd: Some(cwd),
            });
        }

        let layout = tab.layout.to_saved();
        Some(TabSaveCapture::TabSnapshot {
            profile_id,
            layout,
            panes: pane_snaps,
        })
    }

    /// Focused Bound Local pane → `(profile_id, live cwd)` for **Save**.
    /// Refreshes via `process_cwd` (user-initiated; not used on quit).
    pub fn capture_focused_bound_local_cwd_for_save(
        &mut self,
        tab_id: Uuid,
        cx: &mut Context<Self>,
    ) -> Option<(Uuid, std::path::PathBuf)> {
        match self.capture_tab_for_profile_save(tab_id, cx)? {
            TabSaveCapture::CommonCwd { profile_id, cwd } => {
                let path = cwd.filter(|s| !s.trim().is_empty()).map(std::path::PathBuf::from)?;
                Some((profile_id, path))
            }
            TabSaveCapture::TabSnapshot { .. } => None,
        }
    }

    pub fn snapshot_for_persist(&self) -> (Vec<(Uuid, Option<String>)>, usize) {
        // Bound tab = any Bound pane (not only focused — split must not drop restore).
        let tabs: Vec<(Uuid, Option<String>)> = self
            .tabs
            .iter()
            .filter_map(|t| {
                let pid = t.bound_profile_id()?;
                Some((pid, Some(t.title.clone())))
            })
            .collect();
        let active = self
            .active
            .and_then(|id| {
                self.tabs
                    .iter()
                    .filter(|t| t.bound_profile_id().is_some())
                    .position(|t| t.id == id)
            })
            .unwrap_or(0);
        (tabs, active)
    }

    /// Ctrl+N / Ctrl+T / +: ephemeral Local session (not in sidebar).
    pub fn open_ephemeral_local(
        &mut self,
        store: &Entity<WorkspaceStore>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (default_shell, font_family) = {
            let s = store.read(cx);
            (s.settings.default_shell.clone(), s.settings.font_family.clone())
        };
        let kind = ProfileKind::Local {
            shell: default_shell.clone(),
            cwd: None,
            env: Vec::new(),
            args: Vec::new(),
        };
        self.begin_local_async(
            None,
            &kind,
            "Shell",
            default_shell.as_deref(),
            &font_family,
            store,
            None,
            cx,
        );
    }

    /// Ephemeral Docker exec Tab (from Docker picker). Not in sidebar.
    pub fn open_ephemeral_docker(
        &mut self,
        container_id: &str,
        label: &str,
        store: &Entity<WorkspaceStore>,
        cx: &mut Context<Self>,
    ) {
        let (default_shell, font_family) = {
            let s = store.read(cx);
            (s.settings.default_shell.clone(), s.settings.font_family.clone())
        };
        let kind = crate::session::docker::exec_profile_kind(container_id);
        let tab_label = if label.trim().is_empty() {
            format!("docker · {}", &container_id[..container_id.len().min(12)])
        } else {
            label.to_string()
        };
        self.begin_local_async(
            None,
            &kind,
            &tab_label,
            default_shell.as_deref(),
            &font_family,
            store,
            None,
            cx,
        );
    }

    /// Duplicate focused session as a new ephemeral tab.
    pub fn duplicate_active_ephemeral(
        &mut self,
        store: &Entity<WorkspaceStore>,
        password: Option<String>,
        jump_password: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SessionOpResult {
        let Some(tab) = self.active_tab() else {
            return SessionOpResult::Done;
        };
        let Some(source) = tab.focused_pane() else {
            return SessionOpResult::Done;
        };
        let kind = source.kind.clone();
        let label = source.label.clone();
        let auth_pid = source.credentials_profile_id();
        let source_password = source.session_password.clone();
        let source_jump_password = source.session_jump_password.clone();
        let source_sudo_password = source.session_sudo_password.clone();
        let live_cwd = source
            .terminal
            .as_ref()
            .and_then(|t| t.read(cx).working_directory());
        let source_forwards = source.ssh_forwards.clone();

        let (default_shell, font_family) = {
            let s = store.read(cx);
            (s.settings.default_shell.clone(), s.settings.font_family.clone())
        };

        match &kind {
            ProfileKind::Local { .. } => {
                match self.spawn_local(
                    None,
                    &kind,
                    &label,
                    default_shell.as_deref(),
                    &font_family,
                    store,
                    live_cwd,
                    window,
                    cx,
                ) {
                    Ok(pane) => {
                        let title = self.unique_tab_title(&label);
                        let tab = wrap_pane_as_tab(title, pane);
                        let id = tab.id;
                        self.tabs.push(tab);
                        self.active = Some(id);
                        cx.notify();
                    }
                    Err(err) => eprintln!("loom: duplicate local failed: {err:#}"),
                }
                SessionOpResult::Done
            }
            ProfileKind::Ssh { .. } => {
                let auto_forwards =
                    collect_auto_forwards(store, auth_pid, source_forwards.as_ref(), cx);
                let pseudo = Profile {
                    id: auth_pid.unwrap_or_else(Uuid::nil),
                    name: label.clone(),
                    kind: kind.clone(),
                    forwards: Vec::new(),
                    layout: None,
                    panes: None,
                };
                match (
                    resolve_ssh_auth(&pseudo, password.or(source_password)),
                    resolve_jump_params(&pseudo, jump_password.or(source_jump_password)),
                ) {
                    (Ok(Some(auth)), Ok(jump))
                        if !(pseudo.kind.ssh_jump().is_some() && jump.is_none()) =>
                    {
                        let pane_id = Uuid::new_v4();
                        let pane = PaneSession {
                            id: pane_id,
                            profile_id: None,
                            auth_profile_id: auth_pid,
                            session_password: session_password_from_auth(&auth),
                            session_jump_password: session_jump_password_from(&jump),
                            session_sudo_password: source_sudo_password.clone(),
                            kind: kind.clone(),
                            label: label.clone(),
                            state: ConnectionState::Connecting,
                            status_message: kind.ssh_connecting_status(),
                            terminal: None,
                            pty_master: None,
                            pty_killer: None,
                            pty_writer: None,
                            ssh_shutdown: None,
                            ssh_sftp: None,
                            ssh_transfer_target: None,
                            ssh_forwards: None,
                            local_auto_restarts_left: 0,
                            _term_subscriptions: Vec::new(),
                        };
                        let title = self.unique_tab_title(&label);
                        let tab = wrap_pane_as_tab(title, pane);
                        let tab_id = tab.id;
                        self.tabs.push(tab);
                        self.active = Some(tab_id);
                        cx.notify();
                        self.spawn_ssh_connect_kind(
                            tab_id,
                            pane_id,
                            &kind,
                            auth,
                            jump,
                            auto_forwards,
                            &font_family,
                            None,
                            cx,
                        );
                        SessionOpResult::Done
                    }
                    (Ok(None), _) => {
                        if let Some(pid) = auth_pid {
                            SessionOpResult::NeedsPassword {
                                profile_id: pid,
                                title: label,
                                role: SshPasswordRole::Target,
                            }
                        } else {
                            AppBus::emit(
                                &self.app_bus,
                                AppBusEvent::Toast(
                                    "Duplicate needs a saved SSH password — open from sidebar or Save As… first"
                                        .into(),
                                ),
                                cx,
                            );
                            SessionOpResult::Done
                        }
                    }
                    (Ok(Some(_)), Ok(None)) if pseudo.kind.ssh_jump().is_some() => {
                        if let Some(pid) = auth_pid {
                            SessionOpResult::NeedsPassword {
                                profile_id: pid,
                                title: label,
                                role: SshPasswordRole::Jump,
                            }
                        } else {
                            AppBus::emit(
                                &self.app_bus,
                                AppBusEvent::Toast(
                                    "Duplicate needs a saved jump password — open from sidebar or Save As… first"
                                        .into(),
                                ),
                                cx,
                            );
                            SessionOpResult::Done
                        }
                    }
                    (Err(err), _) | (_, Err(err)) => {
                        eprintln!("loom: duplicate SSH failed: {err:#}");
                        SessionOpResult::Done
                    }
                    _ => SessionOpResult::Done,
                }
            }
        }
    }

    /// Bind all ephemeral panes in a tab to a newly saved profile (Save As…).
    pub fn bind_ephemeral_panes_in_tab(
        &mut self,
        tab_id: Uuid,
        profile_id: Uuid,
        label: String,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) else {
            return;
        };
        for pane in tab.panes.values_mut() {
            if pane.profile_id.is_none() {
                pane.profile_id = Some(profile_id);
                pane.auth_profile_id = None;
                pane.label = label.clone();
            }
        }
        tab.title = label;
        cx.notify();
    }

    /// Save As… from a Bound focus: rebind focused pane + ephemerals to the new Profile.
    /// Sibling Bound panes keep their original Profile (like Save As leaving the old file).
    pub fn rebind_focused_and_ephemeral_to_profile(
        &mut self,
        tab_id: Uuid,
        profile_id: Uuid,
        label: String,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) else {
            return;
        };
        let focused = tab.focused;
        for (id, pane) in tab.panes.iter_mut() {
            if *id == focused || pane.profile_id.is_none() {
                pane.profile_id = Some(profile_id);
                pane.auth_profile_id = None;
                pane.label = label.clone();
            }
        }
        tab.title = label;
        cx.notify();
    }

    /// Bind an ephemeral pane to a newly saved profile id.
    pub fn bind_focused_to_profile(
        &mut self,
        tab_id: Uuid,
        profile_id: Uuid,
        label: String,
        cx: &mut Context<Self>,
    ) {
        self.bind_ephemeral_panes_in_tab(tab_id, profile_id, label, cx);
    }
}

impl Drop for TabManager {
    fn drop(&mut self) {
        self.teardown_all();
    }
}

fn wire_terminal_session(
    terminal: &Entity<TerminalView>,
    working_dir: Option<std::path::PathBuf>,
    cx: &mut Context<TabManager>,
) -> Vec<Subscription> {
    terminal.update(cx, |t, cx| {
        t.set_working_directory(working_dir, cx);
    });
    let sub = cx.subscribe(terminal, |this, term, event: &TerminalViewEvent, cx| {
        let Some(pane_id) = this.pane_id_for_terminal(&term) else {
            return;
        };
        match event {
            TerminalViewEvent::FocusRequested => {
                this.focus_pane_id(pane_id, cx);
            }
            TerminalViewEvent::CloseRequested => {
                this.close_pane(pane_id, None, cx);
            }
            TerminalViewEvent::SplitRequested(direction) => {
                this.focus_pane_id(pane_id, cx);
                AppBus::emit(
                    &this.app_bus,
                    AppBusEvent::SplitPane {
                        pane_id,
                        direction: split_direction_from_terminal(*direction),
                    },
                    cx,
                );
            }
            TerminalViewEvent::DuplicateTabRequested => {
                this.focus_pane_id(pane_id, cx);
                AppBus::emit(&this.app_bus, AppBusEvent::DuplicateActiveTab, cx);
            }
            TerminalViewEvent::SessionEnded => {
                this.on_pane_session_ended(pane_id, cx);
            }
            TerminalViewEvent::WorkingDirectoryChanged(path) => {
                if let Some(pane) = this
                    .tabs
                    .iter_mut()
                    .find_map(|t| t.panes.get_mut(&pane_id))
                {
                    // Session-only memory for Local (not Docker): do not write Profile on cd.
                    if pane.kind.is_local() && !pane.kind.is_docker_local() {
                        if let ProfileKind::Local { cwd, .. } = &mut pane.kind {
                            *cwd = Some(path.clone());
                        }
                    }
                }
                AppBus::emit(
                    &this.app_bus,
                    AppBusEvent::WorkingDirectoryChanged {
                        pane_id,
                        path: path.clone(),
                    },
                    cx,
                );
                cx.notify();
            }
        }
    });
    vec![sub]
}

fn split_direction_from_terminal(direction: TerminalSplitDirection) -> SplitDirection {
    match direction {
        TerminalSplitDirection::Left => SplitDirection::Left,
        TerminalSplitDirection::Right => SplitDirection::Right,
        TerminalSplitDirection::Up => SplitDirection::Up,
        TerminalSplitDirection::Down => SplitDirection::Down,
    }
}

fn wrap_pane_as_tab(title: String, pane: PaneSession) -> TabSession {
    let pane_id = pane.id;
    let mut panes = HashMap::new();
    panes.insert(pane_id, pane);
    TabSession {
        id: Uuid::new_v4(),
        title,
        panes,
        layout: PaneLayout::leaf(pane_id),
        focused: pane_id,
        zoomed: None,
    }
}

/// Live pane cwd string for Tab Save. Local (non-Docker) refreshes via `process_cwd`.
fn pane_cwd_for_save(pane: &mut PaneSession, cx: &mut Context<TabManager>) -> Option<String> {
    let refresh = pane.kind.is_local() && !pane.kind.is_docker_local();
    let from_term = pane.terminal.as_ref().and_then(|term| {
        term.update(cx, |view, cx| {
            if refresh {
                view.refresh_working_directory(cx);
            }
            view.working_directory()
        })
    });
    let from_kind = match &pane.kind {
        ProfileKind::Local { cwd, .. } => cwd.as_ref().map(|p| p.display().to_string()),
        ProfileKind::Ssh { cwd, .. } => cwd.clone(),
    };
    from_term
        .map(|p| p.display().to_string())
        .or(from_kind)
        .filter(|s| !s.trim().is_empty())
}

/// Best-effort `cd` for SSH / Docker shells (POSIX quoting).
fn shell_cd_command(path: &str) -> String {
    let escaped = path.replace('\'', "'\\''");
    format!("cd '{escaped}'\n")
}

fn teardown_pane_io(pane: &mut PaneSession) {
    // Keep `session_password` — reconnect of the same pane still needs it.
    // Drop forward + SFTP handles first so workers shut down before SSH disconnect.
    drop(pane.ssh_forwards.take());
    drop(pane.ssh_sftp.take());
    drop(pane.ssh_transfer_target.take());
    if let Some(tx) = pane.ssh_shutdown.take() {
        let _ = tx.send(());
    }
    let master = pane.pty_master.take();
    let killer = pane.pty_killer.take();
    // Take writer before dropping TerminalView so ClosePseudoConsole runs off-UI.
    let writer = pane.pty_writer.take();
    teardown_pty(killer, master, writer);
}

fn teardown_tab_io(tab: &mut TabSession) {
    for pane in tab.panes.values_mut() {
        teardown_pane_io(pane);
        drop(pane.terminal.take());
    }
}

/// Resolve SSH auth material.
///
/// Password priority (via `password_override`, already merged by callers):
/// explicit prompt / `*_with_password` → pane `session_password` → OS keyring.
fn resolve_ssh_auth(
    profile: &Profile,
    password_override: Option<String>,
) -> anyhow::Result<Option<SshAuthMaterial>> {
    let ProfileKind::Ssh { auth, .. } = &profile.kind else {
        anyhow::bail!("not an SSH profile");
    };
    match auth {
        SshAuth::Password { .. } => {
            if let Some(p) = password_override {
                return Ok(Some(SshAuthMaterial::Password(p)));
            }
            Ok(credentials::get_password(profile.id)?.map(SshAuthMaterial::Password))
        }
        SshAuth::PrivateKey { path } => Ok(Some(SshAuthMaterial::PrivateKey {
            path: path.clone(),
            passphrase: None,
        })),
    }
}

/// Resolve jump-host params. `Ok(None)` means no jump, or jump password still missing
/// (caller checks `profile.kind.ssh_jump()` to distinguish).
fn resolve_jump_params(
    profile: &Profile,
    password_override: Option<String>,
) -> anyhow::Result<Option<SshJumpParams>> {
    let Some(j) = profile.kind.ssh_jump() else {
        return Ok(None);
    };
    let auth = match &j.auth {
        SshAuth::Password { .. } => {
            let pw = match password_override {
                Some(p) => Some(p),
                None => credentials::get_jump_password(profile.id)?,
            };
            let Some(pw) = pw else {
                return Ok(None);
            };
            SshAuthMaterial::Password(pw)
        }
        SshAuth::PrivateKey { path } => SshAuthMaterial::PrivateKey {
            path: path.clone(),
            passphrase: None,
        },
    };
    Ok(Some(SshJumpParams {
        host: j.host.clone(),
        port: j.port,
        user: j.user.clone(),
        auth,
    }))
}

fn terminal_config(
    font_size: f32,
    font_family: &str,
    show_line_numbers: bool,
    show_line_times: bool,
    ansi_palette: AnsiPalette,
) -> TerminalConfig {
    TerminalConfig {
        font_family: font_family.into(),
        font_size: px(font_size),
        cols: 80,
        rows: 24,
        scrollback: 10_000,
        line_height_multiplier: 1.2,
        padding: Edges::all(px(theme::SPACE_2)),
        show_line_numbers,
        show_line_times,
        colors: ansi_color_palette(ansi_palette),
    }
}

/// Historical Loom / Windows Console–like 16 colors (`AnsiPalette::Default`).
fn ansi_color_palette(palette: AnsiPalette) -> ColorPalette {
    match palette {
        AnsiPalette::Default => ColorPalette::builder()
            .background(0x1A, 0x1A, 0x1C)
            .foreground(0xE8, 0xE6, 0xE3)
            .cursor(0xE8, 0xE6, 0xE3)
            .black(0x0C, 0x0C, 0x0C)
            .red(0xC5, 0x0F, 0x1F)
            .green(0x13, 0xA1, 0x0E)
            .yellow(0xC1, 0x9C, 0x00)
            .blue(0x00, 0x37, 0xDA)
            .magenta(0x88, 0x17, 0x98)
            .cyan(0x3A, 0x96, 0xDD)
            .white(0xCC, 0xCC, 0xCC)
            .bright_black(0x76, 0x76, 0x76)
            .bright_red(0xE7, 0x48, 0x56)
            .bright_green(0x16, 0xC6, 0x0C)
            .bright_yellow(0xF9, 0xF1, 0xA5)
            .bright_blue(0x3B, 0x78, 0xFF)
            .bright_magenta(0xB4, 0x00, 0x9E)
            .bright_cyan(0x61, 0xD6, 0xD6)
            .bright_white(0xF2, 0xF2, 0xF2)
            .build(),
        // Brighter blues/cyans for dark-bg `ls` directories (remote LS_COLORS).
        AnsiPalette::Readable => ColorPalette::builder()
            .background(0x1A, 0x1A, 0x1C)
            .foreground(0xE8, 0xE6, 0xE3)
            .cursor(0xE8, 0xE6, 0xE3)
            .black(0x0C, 0x0C, 0x0C)
            .red(0xC5, 0x0F, 0x1F)
            .green(0x13, 0xA1, 0x0E)
            .yellow(0xC1, 0x9C, 0x00)
            .blue(0x5C, 0xA8, 0xFF)
            .magenta(0x88, 0x17, 0x98)
            .cyan(0x5E, 0xC8, 0xE8)
            .white(0xCC, 0xCC, 0xCC)
            .bright_black(0x76, 0x76, 0x76)
            .bright_red(0xE7, 0x48, 0x56)
            .bright_green(0x16, 0xC6, 0x0C)
            .bright_yellow(0xF9, 0xF1, 0xA5)
            .bright_blue(0x82, 0xC0, 0xFF)
            .bright_magenta(0xB4, 0x00, 0x9E)
            .bright_cyan(0x7E, 0xE7, 0xE7)
            .bright_white(0xF2, 0xF2, 0xF2)
            .build(),
        AnsiPalette::HighContrast => ColorPalette::builder()
            .background(0x1A, 0x1A, 0x1C)
            .foreground(0xFF, 0xFF, 0xFF)
            .cursor(0xFF, 0xFF, 0xFF)
            .black(0x00, 0x00, 0x00)
            .red(0xFF, 0x55, 0x55)
            .green(0x55, 0xFF, 0x55)
            .yellow(0xFF, 0xFF, 0x55)
            .blue(0x77, 0xB4, 0xFF)
            .magenta(0xFF, 0x55, 0xFF)
            .cyan(0x55, 0xFF, 0xFF)
            .white(0xEE, 0xEE, 0xEE)
            .bright_black(0x99, 0x99, 0x99)
            .bright_red(0xFF, 0x88, 0x88)
            .bright_green(0x88, 0xFF, 0x88)
            .bright_yellow(0xFF, 0xFF, 0xAA)
            .bright_blue(0xAA, 0xD4, 0xFF)
            .bright_magenta(0xFF, 0x88, 0xFF)
            .bright_cyan(0x88, 0xFF, 0xFF)
            .bright_white(0xFF, 0xFF, 0xFF)
            .build(),
    }
}

pub fn state_color(state: ConnectionState) -> Hsla {
    match state {
        ConnectionState::Connected => theme::SUCCESS,
        ConnectionState::Connecting => theme::TEXT_MUTED,
        ConnectionState::Failed => theme::DANGER,
        ConnectionState::Disconnected | ConnectionState::Idle => theme::TEXT_MUTED,
    }
}

/// Resolve shell path + args for Local spawn.
///
/// With non-empty `args`, never fall back to the platform default shell (would
/// run e.g. pwsh with `-d Ubuntu`). Missing shell → error.
fn resolve_local_spawn(
    configured: Option<&str>,
    args: &[String],
    default_shell: Option<&str>,
) -> anyhow::Result<(String, Vec<String>, Option<String>)> {
    if args.is_empty() {
        let resolved = resolve_shell(configured.or(default_shell));
        return Ok((
            resolved.path,
            Vec::new(),
            resolved.invalid_configured,
        ));
    }
    let shell = configured
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Profile has arguments but no shell executable"))?;
    if !platform::shell_is_runnable(shell) {
        anyhow::bail!("{}", wsl::missing_shell_message(shell, args));
    }
    Ok((shell.to_string(), args.to_vec(), None))
}

/// Enabled Profile forwards, or a copy of the source pane's non-temporary rules.
fn collect_auto_forwards(
    store: &Entity<WorkspaceStore>,
    profile_id: Option<Uuid>,
    source_forwards: Option<&ForwardHandle>,
    cx: &App,
) -> Vec<PortForwardRule> {
    if let Some(pid) = profile_id {
        if let Some(profile) = store.read(cx).workspace.find_profile(pid) {
            let rules: Vec<_> = profile
                .forwards
                .iter()
                .filter(|f| f.enabled)
                .cloned()
                .collect();
            if !rules.is_empty() {
                return rules;
            }
        }
    }
    let Some(handle) = source_forwards else {
        return Vec::new();
    };
    handle
        .snapshot()
        .rows
        .into_iter()
        .filter(|r| !r.temporary)
        .map(|r| PortForwardRule {
            id: r.id,
            kind: crate::model::PortForwardKind::Local,
            bind_host: r.bind_host,
            bind_port: r.bind_port,
            target_host: r.target_host,
            target_port: r.target_port,
            name: r.name,
            enabled: true,
        })
        .collect()
}

/// Rewrite a Bound Docker profile to the stable exec ref (usually container name).
fn persist_bound_docker_ref(
    store: &Entity<WorkspaceStore>,
    profile_id: Uuid,
    exec_ref: &str,
    cx: &mut Context<TabManager>,
) {
    store.update(cx, |s, _| {
        let Some(p) = s.workspace.find_profile_mut(profile_id) else {
            return;
        };
        match &mut p.kind {
            ProfileKind::Local { shell, args, .. } => {
                let prog = shell.as_deref().unwrap_or_else(|| {
                    crate::session::docker::docker_program()
                });
                if crate::session::docker::is_docker_executable(prog) {
                    crate::session::docker::set_exec_container_ref(args, exec_ref);
                    s.mark_dirty();
                }
            }
            ProfileKind::Ssh {
                docker_container, ..
            } => {
                *docker_container = Some(exec_ref.to_string());
                s.mark_dirty();
            }
        }
    });
}
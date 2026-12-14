//! Right context panel — Files (SFTP / local FS) + Info (see docs/CONTEXT_PANEL.md).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use gpui::prelude::*;
use gpui::*;
use uuid::Uuid;

use crate::model::{
    ConnectionState, PersistedTransfer, PersistedTransferDir, PersistedTransferStatus,
    ProfileKind, SshAuth, TransferHistoryFile, format_open_ssh_command, load_transfer_history,
    save_transfer_history, scope_key_from_parts, suggest_free_bind_port,
};
use crate::platform;
use crate::session::compress::{self, CompressFormat};
use crate::session::docker;
use crate::session::docker_fs;
use crate::session::host_info::{self, HostSnapshot};
use crate::session::local_fs;
use crate::session::sftp::{
    RemoteEntry, ResolvedPath, SftpHandle, SftpRequest, TransferCancel, TransferJob,
    TransferOptions, TransferProgress, TransferTarget, join_remote, parent_remote,
    transfer_cancel_flag,
};
use crate::shared::theme;
use crate::ui::file_icon;
use crate::ui::rename_edit::{RenameEdit, typed_text_from_keystroke};
use crate::ui::tab_manager::TabManager;
use crate::ui::tooltip::Tooltip;
use crate::ui::transfer_settings::{
    PendingTransfer, TransferField, TransferSettingsForm, default_download_dir,
};
use crate::ui::workspace_store::WorkspaceStore;

const ICON: f32 = 13.0;

/// Last transfer-progress repaint, used to coalesce progress ticks (see
/// `ContextPanel::request_transfer_repaint`).
static TRANSFER_REPAINT_AT: parking_lot::Mutex<Option<std::time::Instant>> =
    parking_lot::Mutex::new(None);

#[derive(Clone, Copy, PartialEq, Eq)]
enum PanelTab {
    Files,
    Info,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TransferDir {
    Download,
    Upload,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FilesKind {
    Sftp,
    /// Local profile pane (`docker exec`); browse via exec, transfer via `docker cp`.
    Docker,
    Local,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortField {
    Name,
    /// Folder vs file.
    Kind,
    Size,
    Mtime,
    Ext,
}

impl SortField {
    fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Kind => "Type",
            Self::Size => "Size",
            Self::Mtime => "Modified",
            Self::Ext => "Ext",
        }
    }
}

#[derive(Clone)]
enum TransferStatus {
    /// Request is on the transfer lane but the worker has not started it yet.
    Queued,
    Running {
        done: u64,
        total: Option<u64>,
        files_done: Option<u32>,
        files_total: Option<u32>,
    },
    Done {
        /// Present for folder transfers (file count).
        files: Option<u32>,
    },
    Failed(String),
}

struct TransferRow {
    id: Uuid,
    label: String,
    direction: TransferDir,
    status: TransferStatus,
    /// Local path for Reveal (download destination or upload source).
    local_path: Option<PathBuf>,
    /// Download: remote source path. Upload: remote destination directory.
    /// Present for SSH transfers so Permission denied can Retry with sudo.
    remote_path: Option<String>,
    options: TransferOptions,
    /// Last attempt used sudo staging (still show Retry if sudo auth failed).
    used_sudo: bool,
    is_dir: bool,
    /// After a successful download, open with the OS default app (non-blocking).
    open_after: bool,
    /// When the SFTP transfer actually started (after file dialogs).
    started_at: Option<std::time::Instant>,
    /// Set when the transfer finishes or fails.
    elapsed: Option<std::time::Duration>,
    bytes_done: u64,
    bytes_total: Option<u64>,
    /// Coarse phase from the worker (`Copying…`) — rare updates only.
    phase: Option<String>,
    /// Set on Remove/Clear so the SFTP worker aborts and frees the transfer lane.
    cancel: TransferCancel,
}

struct TransferMenu {
    id: Uuid,
    position: Point<Pixels>,
}

struct EntryMenu {
    path: String,
    position: Point<Pixels>,
    /// Flyout under "Compress ▸".
    compress_open: bool,
}

struct PathBarMenu {
    position: Point<Pixels>,
}

enum FilesPrompt {
    NewFolder {
        edit: RenameEdit,
    },
    Rename {
        path: String,
        #[allow(dead_code)]
        is_dir: bool,
        edit: RenameEdit,
    },
    Chmod {
        path: String,
        edit: RenameEdit,
    },
    ConfirmDelete {
        path: String,
        is_dir: bool,
        name: String,
    },
    /// Remote file (double-click / path bar / Open): confirm download to Downloads (or last dest).
    ConfirmDownloadRemote {
        entry: RemoteEntry,
    },
    /// Upload/download settings before starting the transfer.
    TransferSettings(TransferSettingsForm),
    /// Sudo password for elevated retry after Permission denied.
    SudoPassword {
        target: SudoPromptTarget,
        edit: RenameEdit,
        use_session_password: bool,
        has_session_password: bool,
        user: String,
        error: Option<String>,
    },
}

/// What the sudo password prompt will retry.
#[derive(Clone)]
enum SudoPromptTarget {
    Transfer(Uuid),
    /// Files path bar / list — open this remote path with sudo.
    Browse(String),
}

/// Temporary Local forward editor on Info.
struct ForwardTempEdit {
    bind_port: RenameEdit,
    target_host: RenameEdit,
    target_port: RenameEdit,
    name: RenameEdit,
    focus: TempForwardField,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TempForwardField {
    BindPort,
    TargetHost,
    TargetPort,
    Name,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FwdCopyFlash {
    All,
    Rule(Uuid),
}

pub struct ContextPanel {
    store: Entity<WorkspaceStore>,
    tabs: Entity<TabManager>,
    active_tab: PanelTab,
    /// Remote or local cwd for the Files browser.
    cwd: Option<String>,
    home: Option<String>,
    entries: Vec<RemoteEntry>,
    /// Selected entry paths (Ctrl/Shift multi-select).
    selected: HashSet<String>,
    /// Anchor for Shift-range selection / primary target for single-item ops.
    selection_anchor: Option<String>,
    listing: bool,
    error: Option<String>,
    /// Remote path that failed with Permission denied — enables Files “Retry with sudo”.
    browse_sudo_path: Option<String>,
    /// Pane id we last bound file state to.
    bound_pane: Option<Uuid>,
    files_kind: Option<FilesKind>,
    /// Whether the bound pane had a live SFTP handle (forces re-sync after disconnect/reconnect).
    bound_sftp_alive: bool,
    /// Bumps on each List so stale replies are ignored.
    list_gen: u64,
    /// Transfers keyed by stable scope (`profile:{uuid}` / `ssh:user@host:port`),
    /// not pane id — shared across tabs of the same host and restored after quit.
    transfers_by_scope: HashMap<String, Vec<TransferRow>>,
    /// Scope for the currently bound Files pane (drives the Transfers footer).
    bound_transfer_scope: Option<String>,
    transfer_menu: Option<TransferMenu>,
    entry_menu: Option<EntryMenu>,
    path_bar_menu: Option<PathBarMenu>,
    /// Docker Info: Env / Command / Workdir / User (collapsed by default).
    info_docker_details_open: bool,
    prompt: Option<FilesPrompt>,
    /// Last local download destination directory.
    last_download_dir: Option<String>,
    /// Address-bar editor for the Files cwd (copy / paste / Enter to navigate).
    /// Local Windows: `%USERPROFILE%` and other `%NAME%` variables.
    /// Local Linux/macOS, SSH, and Docker: `~` and `~/…`.
    path_edit: RenameEdit,
    editing_path: bool,
    /// Current-directory name filter (files + folders; non-recursive).
    search_edit: RenameEdit,
    editing_search: bool,
    /// Whether the filter input row is visible (opened via toolbar search).
    search_open: bool,
    /// Mouse-drag selection in the filter field.
    search_selecting: bool,
    search_edit_bounds: Option<Bounds<Pixels>>,
    /// Details-list sort (click column headers).
    sort_field: SortField,
    sort_asc: bool,
    /// Host metrics for the Info tab (manual refresh).
    host_info: Option<HostSnapshot>,
    host_info_pane: Option<Uuid>,
    host_info_loading: bool,
    host_info_error: Option<String>,
    /// Bumped on each probe start / files reset so stale Local/SSH/Docker replies are ignored.
    host_info_gen: u64,
    /// Inline Temporary Local forward form on the Info tab.
    forward_temp: Option<ForwardTempEdit>,
    /// Brief "Copied" label flash after clipboard write.
    fwd_copy_flash: Option<FwdCopyFlash>,
    _fwd_copy_flash_task: Option<Task<()>>,
    /// Height share for the file list vs Transfers footer (0.35..=0.9).
    list_ratio: f32,
    files_body_bounds: Option<Bounds<Pixels>>,
    files_sash_drag: bool,
    focus_handle: FocusHandle,
    _prompt_caret_blink: Option<Task<()>>,
    _observe_store: Subscription,
    _observe_tabs: Subscription,
}

#[derive(Clone, Debug)]
pub enum ContextPanelEvent {
    Toast(SharedString),
    /// Files banner asked to reconnect the focused SSH/Docker pane.
    ReconnectPane(Uuid),
}

impl ContextPanel {
    pub fn new(
        store: Entity<WorkspaceStore>,
        tabs: Entity<TabManager>,
        cx: &mut Context<Self>,
    ) -> Self {
        let _observe_store = cx.observe(&store, |_this, _store, cx| cx.notify());
        let _observe_tabs = cx.observe(&tabs, |this, _tabs, cx| {
            this.sync_session(cx);
            cx.notify();
        });
        let list_ratio = store
            .read(cx)
            .ui_state
            .context_files_list_ratio
            .clamp(0.35, 0.9);
        let mut panel = Self {
            store,
            tabs,
            active_tab: PanelTab::Files,
            cwd: None,
            home: None,
            entries: Vec::new(),
            selected: HashSet::new(),
            selection_anchor: None,
            listing: false,
            error: None,
            browse_sudo_path: None,
            bound_pane: None,
            files_kind: None,
            bound_sftp_alive: false,
            list_gen: 0,
            transfers_by_scope: Self::load_transfers_from_disk(),
            bound_transfer_scope: None,
            transfer_menu: None,
            entry_menu: None,
            path_bar_menu: None,
            info_docker_details_open: false,
            prompt: None,
            last_download_dir: None,
            path_edit: RenameEdit::new(""),
            editing_path: false,
            search_edit: RenameEdit::new(""),
            editing_search: false,
            search_open: false,
            search_selecting: false,
            search_edit_bounds: None,
            sort_field: SortField::Name,
            sort_asc: true,
            host_info: None,
            host_info_pane: None,
            host_info_loading: false,
            host_info_error: None,
            host_info_gen: 0,
            forward_temp: None,
            fwd_copy_flash: None,
            _fwd_copy_flash_task: None,
            list_ratio,
            files_body_bounds: None,
            files_sash_drag: false,
            focus_handle: cx.focus_handle(),
            _prompt_caret_blink: None,
            _observe_store,
            _observe_tabs,
        };
        panel.sync_session(cx);
        panel
    }

    fn focused_sftp(&self, cx: &App) -> Option<(Uuid, SftpHandle)> {
        let tab = self.tabs.read(cx).active_tab()?;
        let pane = tab.focused_pane()?;
        let id = pane.id;
        let sftp = pane.ssh_sftp.clone()?;
        Some((id, sftp))
    }

    /// Focused SSH pane + connect info for a dedicated transfer connection.
    fn focused_transfer(&self, cx: &App) -> Option<(Uuid, TransferTarget)> {
        let tab = self.tabs.read(cx).active_tab()?;
        let pane = tab.focused_pane()?;
        Some((pane.id, pane.ssh_transfer_target.clone()?))
    }

    /// Transfer connect info for the focused pane (Docker-over-SSH paths).
    fn focused_transfer_target(&self, cx: &App) -> Option<TransferTarget> {
        self.focused_transfer(cx).map(|(_, t)| t)
    }

    /// SSH SFTP, Docker container FS, or a Local profile pane for filesystem browsing.
    ///
    /// SSH panes stay bound even while Connecting / Disconnected (`sftp` may be `None`)
    /// so the Files tab can show a real status instead of the empty-session copy.
    fn focused_files(&self, cx: &App) -> Option<(Uuid, FilesKind, Option<SftpHandle>)> {
        let tab = self.tabs.read(cx).active_tab()?;
        let pane = tab.focused_pane()?;
        let id = pane.id;
        // Docker Local / Docker-over-SSH before plain Local or host SFTP.
        if pane.kind.is_docker_local() {
            return Some((id, FilesKind::Docker, None));
        }
        if pane.kind.is_docker_ssh() {
            return Some((id, FilesKind::Docker, pane.ssh_sftp.clone()));
        }
        if matches!(pane.kind, ProfileKind::Ssh { .. }) {
            return Some((id, FilesKind::Sftp, pane.ssh_sftp.clone()));
        }
        if pane.kind.is_local() {
            return Some((id, FilesKind::Local, None));
        }
        None
    }

    fn focused_pane_state(&self, cx: &App) -> Option<(Uuid, ConnectionState)> {
        let pane = self.tabs.read(cx).active_tab()?.focused_pane()?;
        Some((pane.id, pane.state))
    }

    /// `(pane_id, container_id, optional SFTP handle for Docker-over-SSH)`.
    fn focused_docker(
        &self,
        cx: &App,
    ) -> Option<(Uuid, String, Option<SftpHandle>)> {
        let tab = self.tabs.read(cx).active_tab()?;
        let pane = tab.focused_pane()?;
        let id = docker_fs::container_id_from_kind(&pane.kind)?.to_string();
        let sftp = if pane.kind.is_docker_ssh() {
            pane.ssh_sftp.clone()
        } else {
            None
        };
        Some((pane.id, id, sftp))
    }

    fn focused_docker_container(&self, cx: &App) -> Option<(Uuid, String)> {
        let (pane_id, container, _) = self.focused_docker(cx)?;
        Some((pane_id, container))
    }

    fn files_supports_transfer(&self) -> bool {
        matches!(
            self.files_kind,
            Some(FilesKind::Sftp | FilesKind::Docker)
        )
    }

    fn clear_file_selection(&mut self) {
        self.selected.clear();
        self.selection_anchor = None;
    }

    fn select_only_file(&mut self, path: String) {
        self.selected.clear();
        self.selected.insert(path.clone());
        self.selection_anchor = Some(path);
    }

    /// Primary path for single-item ops (rename / chmod / open).
    fn primary_selected_path(&self) -> Option<&String> {
        if let Some(anchor) = self.selection_anchor.as_ref() {
            if self.selected.contains(anchor) {
                return Some(anchor);
            }
        }
        self.selected.iter().next()
    }

    fn select_file_click(&mut self, path: String, mods: Modifiers) {
        if mods.shift {
            let visible: Vec<String> = self
                .filtered_entries()
                .into_iter()
                .map(|e| e.path)
                .collect();
            let anchor = self
                .selection_anchor
                .clone()
                .or_else(|| self.selected.iter().next().cloned())
                .unwrap_or_else(|| path.clone());
            let Some(a) = visible.iter().position(|p| *p == anchor) else {
                self.select_only_file(path);
                return;
            };
            let Some(b) = visible.iter().position(|p| *p == path) else {
                self.select_only_file(path);
                return;
            };
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            self.selected = visible[lo..=hi].iter().cloned().collect();
            self.selection_anchor = Some(anchor);
            return;
        }
        if mods.secondary() {
            if self.selected.contains(&path) {
                self.selected.remove(&path);
                if self.selection_anchor.as_ref() == Some(&path) {
                    self.selection_anchor = self.selected.iter().next().cloned();
                }
            } else {
                self.selected.insert(path.clone());
                self.selection_anchor = Some(path);
            }
            return;
        }
        self.select_only_file(path);
    }

    fn reset_files_state(&mut self) {
        self.list_gen = self.list_gen.wrapping_add(1);
        self.cwd = None;
        self.home = None;
        self.entries.clear();
        self.clear_file_selection();
        self.error = None;
        self.browse_sudo_path = None;
        self.listing = false;
        self.transfer_menu = None;
        self.entry_menu = None;
        self.prompt = None;
        self.path_edit = RenameEdit::new("");
        self.editing_path = false;
        self.search_edit = RenameEdit::new("");
        self.editing_search = false;
        self.search_open = false;
        self.search_selecting = false;
        self.search_edit_bounds = None;
        self._prompt_caret_blink = None;
        self.host_info = None;
        self.host_info_pane = None;
        self.host_info_loading = false;
        self.host_info_error = None;
        self.host_info_gen = self.host_info_gen.wrapping_add(1);
    }

    fn load_transfers_from_disk() -> HashMap<String, Vec<TransferRow>> {
        let file = load_transfer_history();
        let mut map = HashMap::new();
        for (scope, rows) in file.by_scope {
            if !Self::is_stable_transfer_scope(&scope) {
                continue;
            }
            let restored: Vec<TransferRow> = rows
                .into_iter()
                .filter_map(Self::row_from_persisted)
                .collect();
            if !restored.is_empty() {
                map.insert(scope, restored);
            }
        }
        map
    }

    fn is_stable_transfer_scope(scope: &str) -> bool {
        scope.starts_with("profile:") || scope.starts_with("ssh:")
    }

    fn transfer_scope_for_pane(&self, pane_id: Uuid, cx: &App) -> String {
        let Some(pane) = self
            .tabs
            .read(cx)
            .tabs
            .iter()
            .find_map(|t| t.panes.get(&pane_id))
        else {
            return format!("pane:{pane_id}");
        };
        match &pane.kind {
            ProfileKind::Ssh {
                host, port, user, ..
            } => scope_key_from_parts(
                pane.credentials_profile_id(),
                Some(user.as_str()),
                Some(host.as_str()),
                Some(*port),
            )
            .unwrap_or_else(|| format!("pane:{pane_id}")),
            _ => format!("pane:{pane_id}"),
        }
    }

    fn row_from_persisted(p: PersistedTransfer) -> Option<TransferRow> {
        let status = match p.status {
            PersistedTransferStatus::Done { files } => TransferStatus::Done { files },
            PersistedTransferStatus::Failed { message } => TransferStatus::Failed(message),
        };
        let direction = match p.direction {
            PersistedTransferDir::Download => TransferDir::Download,
            PersistedTransferDir::Upload => TransferDir::Upload,
        };
        Some(TransferRow {
            id: p.id,
            label: p.label,
            direction,
            status,
            local_path: p.local_path.map(PathBuf::from),
            remote_path: p.remote_path,
            options: TransferOptions::default(),
            used_sudo: false,
            is_dir: p.is_dir,
            open_after: false,
            started_at: None,
            elapsed: p.elapsed_ms.map(std::time::Duration::from_millis),
            bytes_done: p.bytes_done,
            bytes_total: p.bytes_total,
            phase: None,
            cancel: transfer_cancel_flag(),
        })
    }

    fn persisted_from_row(row: &TransferRow) -> Option<PersistedTransfer> {
        let status = match &row.status {
            TransferStatus::Done { files } => PersistedTransferStatus::Done { files: *files },
            TransferStatus::Failed(message) => PersistedTransferStatus::Failed {
                message: message.clone(),
            },
            TransferStatus::Queued | TransferStatus::Running { .. } => return None,
        };
        Some(PersistedTransfer {
            id: row.id,
            label: row.label.clone(),
            direction: match row.direction {
                TransferDir::Download => PersistedTransferDir::Download,
                TransferDir::Upload => PersistedTransferDir::Upload,
            },
            status,
            local_path: row
                .local_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            remote_path: row.remote_path.clone(),
            is_dir: row.is_dir,
            bytes_done: row.bytes_done,
            bytes_total: row.bytes_total,
            elapsed_ms: row.elapsed.map(|d| d.as_millis() as u64),
            finished_at: Some(crate::model::transfer_history::now_unix_secs()),
        })
    }

    /// Write finished transfer rows for stable scopes to disk.
    pub fn flush_transfer_history(&self) {
        let mut file = TransferHistoryFile::default();
        for (scope, rows) in &self.transfers_by_scope {
            if !Self::is_stable_transfer_scope(scope) {
                continue;
            }
            let persisted: Vec<PersistedTransfer> = rows
                .iter()
                .filter_map(Self::persisted_from_row)
                .take(crate::model::transfer_history::MAX_PER_SCOPE)
                .collect();
            if !persisted.is_empty() {
                file.by_scope.insert(scope.clone(), persisted);
            }
        }
        file.trim();
        if let Err(error) = save_transfer_history(&file) {
            eprintln!("loom: failed to save transfer history: {error:#}");
        }
    }

    /// Cancel in-flight jobs for scopes with no live panes; keep finished history.
    fn prune_closed_pane_transfers(&mut self, cx: &App) {
        let pane_ids: Vec<Uuid> = self
            .tabs
            .read(cx)
            .tabs
            .iter()
            .flat_map(|t| t.panes.keys().copied())
            .collect();
        let live_scopes: std::collections::HashSet<String> = pane_ids
            .iter()
            .map(|id| self.transfer_scope_for_pane(*id, cx))
            .collect();
        let scopes: Vec<String> = self.transfers_by_scope.keys().cloned().collect();
        let mut dirty = false;
        for scope in scopes {
            if live_scopes.contains(&scope) {
                continue;
            }
            let drop_scope = {
                let Some(rows) = self.transfers_by_scope.get_mut(&scope) else {
                    continue;
                };
                for row in rows.iter() {
                    if matches!(
                        row.status,
                        TransferStatus::Queued | TransferStatus::Running { .. }
                    ) {
                        row.cancel
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                let before = rows.len();
                rows.retain(|r| {
                    !matches!(
                        r.status,
                        TransferStatus::Queued | TransferStatus::Running { .. }
                    )
                });
                if rows.len() != before {
                    dirty = true;
                }
                rows.is_empty() || !Self::is_stable_transfer_scope(&scope)
            };
            if drop_scope && self.transfers_by_scope.remove(&scope).is_some() {
                dirty = true;
            }
        }
        if dirty {
            self.flush_transfer_history();
        }
    }

    fn current_transfers(&self) -> &[TransferRow] {
        match &self.bound_transfer_scope {
            Some(scope) => self
                .transfers_by_scope
                .get(scope)
                .map(|v| v.as_slice())
                .unwrap_or(&[]),
            None => &[],
        }
    }

    fn pane_transfers_mut(&mut self, pane_id: Uuid, cx: &App) -> &mut Vec<TransferRow> {
        let scope = self.transfer_scope_for_pane(pane_id, cx);
        self.transfers_by_scope.entry(scope).or_default()
    }

    fn find_transfer_mut(&mut self, id: Uuid) -> Option<&mut TransferRow> {
        for rows in self.transfers_by_scope.values_mut() {
            if let Some(row) = rows.iter_mut().find(|t| t.id == id) {
                return Some(row);
            }
        }
        None
    }

    fn find_transfer(&self, id: Uuid) -> Option<&TransferRow> {
        self.transfers_by_scope
            .values()
            .flat_map(|rows| rows.iter())
            .find(|t| t.id == id)
    }

    fn sync_session(&mut self, cx: &mut Context<Self>) {
        self.prune_closed_pane_transfers(cx);
        let Some((pane_id, kind, sftp)) = self.focused_files(cx) else {
            if self.bound_pane.take().is_some() || self.files_kind.take().is_some() {
                self.bound_transfer_scope = None;
                self.bound_sftp_alive = false;
                self.reset_files_state();
            }
            return;
        };
        let scope = self.transfer_scope_for_pane(pane_id, cx);
        let sftp_alive = sftp.is_some();
        if self.bound_pane == Some(pane_id)
            && self.files_kind == Some(kind)
            && self.bound_sftp_alive == sftp_alive
            && self.bound_transfer_scope.as_ref() == Some(&scope)
        {
            // SFTP handle still missing: refresh Connecting / Disconnected banner.
            if !sftp_alive && kind == FilesKind::Sftp {
                let msg = self.sftp_unavailable_message(cx);
                if self.error.as_ref() != Some(&msg) {
                    self.error = Some(msg);
                    cx.notify();
                }
            }
            return;
        }
        self.bound_pane = Some(pane_id);
        self.bound_transfer_scope = Some(scope);
        self.files_kind = Some(kind);
        self.bound_sftp_alive = sftp_alive;
        self.reset_files_state();
        // Follow the focused pane’s known cwd (OSC / spawn cache). Home button still
        // uses go_home_* (SSH session home / container $HOME / local fallback).
        self.open_files_for_focused_pane(kind, sftp, cx);
    }

    /// Start Files at the focused pane’s working directory when known.
    fn open_files_for_focused_pane(
        &mut self,
        kind: FilesKind,
        sftp: Option<SftpHandle>,
        cx: &mut Context<Self>,
    ) {
        let pane_cwd = self.focused_pane_working_directory(cx);
        match kind {
            FilesKind::Local => {
                let home = pane_cwd.unwrap_or_else(default_local_home);
                self.home = Some(home.clone());
                self.load_dir(home, cx);
            }
            FilesKind::Sftp => {
                let Some(sftp) = sftp else {
                    self.error = Some(self.sftp_unavailable_message(cx));
                    cx.notify();
                    return;
                };
                if let Some(cwd) = pane_cwd {
                    // Cache session home in the background for `~` expansion; list cwd now.
                    self.prefetch_sftp_home(sftp.clone(), cx);
                    self.home = self.home.clone().or_else(|| Some(cwd.clone()));
                    self.load_dir(cwd, cx);
                } else {
                    self.go_home_sftp(sftp, cx);
                }
            }
            FilesKind::Docker => {
                // Prefetch inspect mounts so Files can offer “Copy host path”.
                self.ensure_host_info(cx);
                if let Some(cwd) = pane_cwd.filter(|p| p.starts_with('/')) {
                    self.prefetch_docker_home(cx);
                    self.home = self.home.clone().or_else(|| Some(cwd.clone()));
                    self.load_dir(cwd, cx);
                } else {
                    self.go_home_docker(cx);
                }
            }
        }
    }

    /// Cached terminal cwd for the focused pane (OSC / initial cd — OK for Files paint).
    fn focused_pane_working_directory(&self, cx: &App) -> Option<String> {
        self.tabs
            .read(cx)
            .active_tab()?
            .focused_pane()?
            .terminal
            .as_ref()?
            .read(cx)
            .working_directory()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|s| !s.trim().is_empty())
    }

    /// Terminal cwd changed (OSC) — keep Files in sync with the bound pane.
    pub fn on_pane_cwd_changed(
        &mut self,
        pane_id: Uuid,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if self.bound_pane != Some(pane_id) {
            return;
        }
        // Don't yank the path bar / modal out from under the user.
        if self.editing_path || self.prompt.is_some() {
            return;
        }
        let path_str = path.to_string_lossy().into_owned();
        if path_str.trim().is_empty() {
            return;
        }
        if self.cwd.as_ref() == Some(&path_str) {
            return;
        }
        match self.files_kind {
            Some(FilesKind::Docker) if !path_str.starts_with('/') => return,
            Some(FilesKind::Sftp | FilesKind::Docker | FilesKind::Local) => {
                self.load_dir(path_str, cx);
            }
            None => {}
        }
    }

    fn prefetch_sftp_home(&mut self, sftp: SftpHandle, cx: &mut Context<Self>) {
        if self.home.as_ref().is_some_and(|h| !h.is_empty()) {
            return;
        }
        let (tx, rx) = flume::bounded(1);
        if sftp.request(SftpRequest::Home { reply: tx }).is_err() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let result = rx.recv_async().await;
            this.update(cx, |this, _cx| {
                if let Ok(Ok(home)) = result {
                    if this.home.as_ref().map_or(true, |h| h.is_empty()) {
                        this.home = Some(home);
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn prefetch_docker_home(&mut self, cx: &mut Context<Self>) {
        if self.home.as_ref().is_some_and(|h| !h.is_empty()) {
            return;
        }
        let Some((_, container, sftp)) = self.focused_docker(cx) else {
            return;
        };
        if let Some(sftp) = sftp {
            let (tx, rx) = flume::bounded(1);
            if sftp
                .request(SftpRequest::DockerHome {
                    container,
                    reply: tx,
                })
                .is_err()
            {
                return;
            }
            cx.spawn(async move |this, cx| {
                let result = rx.recv_async().await;
                this.update(cx, |this, _cx| {
                    if let Ok(Ok(home)) = result {
                        if this.home.as_ref().map_or(true, |h| h.is_empty()) {
                            this.home = Some(home);
                        }
                    }
                })
                .ok();
            })
            .detach();
            return;
        }
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { docker_fs::home_dir(&container) })
                .await;
            this.update(cx, |this, _cx| {
                if let Ok(home) = result {
                    if this.home.as_ref().map_or(true, |h| h.is_empty()) {
                        this.home = Some(home);
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn sftp_unavailable_message(&self, cx: &App) -> String {
        match self.focused_pane_state(cx).map(|(_, s)| s) {
            Some(ConnectionState::Connecting) => "Connecting…".into(),
            Some(ConnectionState::Disconnected) | Some(ConnectionState::Failed) => {
                "Disconnected — reconnect to browse files".into()
            }
            _ => "SFTP unavailable".into(),
        }
    }

    fn files_can_reconnect(&self, cx: &App) -> bool {
        matches!(
            self.focused_pane_state(cx).map(|(_, s)| s),
            Some(ConnectionState::Disconnected | ConnectionState::Failed)
        )
    }

    fn go_home_sftp(&mut self, sftp: SftpHandle, cx: &mut Context<Self>) {
        let (tx, rx) = flume::bounded(1);
        if sftp.request(SftpRequest::Home { reply: tx }).is_err() {
            self.error = Some(self.sftp_unavailable_message(cx));
            return;
        }
        self.listing = true;
        cx.spawn(async move |this, cx| {
            let result = rx.recv_async().await;
            this.update(cx, |this, cx| {
                this.listing = false;
                match result {
                    Ok(Ok(home)) => {
                        this.home = Some(home.clone());
                        this.load_dir(home, cx);
                    }
                    Ok(Err(err)) => {
                        this.error = Some(format!("{err:#}"));
                        cx.notify();
                    }
                    Err(_) => {
                        this.error = Some("SFTP home request cancelled".into());
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn go_home_local(&mut self, cx: &mut Context<Self>) {
        let home = self
            .tabs
            .read(cx)
            .active_tab()
            .and_then(|t| t.focused_pane())
            .and_then(|p| p.terminal.as_ref())
            .and_then(|t| t.read(cx).working_directory())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(default_local_home);
        self.home = Some(home.clone());
        self.load_dir(home, cx);
    }

    fn go_home_docker(&mut self, cx: &mut Context<Self>) {
        let Some((_, container, sftp)) = self.focused_docker(cx) else {
            self.error = Some("Docker container unavailable".into());
            cx.notify();
            return;
        };
        if let Some(sftp) = sftp {
            let (tx, rx) = flume::bounded(1);
            if sftp
                .request(SftpRequest::DockerHome {
                    container,
                    reply: tx,
                })
                .is_err()
            {
                self.error = Some("SSH session unavailable".into());
                cx.notify();
                return;
            }
            self.listing = true;
            self.error = None;
            cx.notify();
            cx.spawn(async move |this, cx| {
                let result = rx.recv_async().await;
                this.update(cx, |this, cx| {
                    this.listing = false;
                    match result {
                        Ok(Ok(home)) => {
                            this.home = Some(home.clone());
                            this.load_dir(home, cx);
                        }
                        Ok(Err(err)) => {
                            this.error = Some(format!("{err:#}"));
                            cx.notify();
                        }
                        Err(_) => {
                            this.error = Some("Docker home request cancelled".into());
                            cx.notify();
                        }
                    }
                })
                .ok();
            })
            .detach();
            return;
        }
        self.listing = true;
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { docker_fs::home_dir(&container) })
                .await;
            this.update(cx, |this, cx| {
                this.listing = false;
                match result {
                    Ok(home) => {
                        this.home = Some(home.clone());
                        this.load_dir(home, cx);
                    }
                    Err(err) => {
                        this.error = Some(format!("{err:#}"));
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn go_home(&mut self, cx: &mut Context<Self>) {
        match self.files_kind {
            Some(FilesKind::Sftp) => {
                if let Some((_, sftp)) = self.focused_sftp(cx) {
                    self.go_home_sftp(sftp, cx);
                }
            }
            Some(FilesKind::Docker) => self.go_home_docker(cx),
            Some(FilesKind::Local) => self.go_home_local(cx),
            None => {}
        }
    }

    fn load_dir(&mut self, path: String, cx: &mut Context<Self>) {
        match self.files_kind {
            Some(FilesKind::Sftp) => self.load_dir_sftp(path, cx),
            Some(FilesKind::Docker) => self.load_dir_docker(path, cx),
            Some(FilesKind::Local) => self.load_dir_local(path, cx),
            None => {
                self.error = Some("No file session".into());
                cx.notify();
            }
        }
    }

    fn load_dir_sftp(&mut self, path: String, cx: &mut Context<Self>) {
        let Some((_, sftp)) = self.focused_sftp(cx) else {
            self.error = Some("No SSH session".into());
            cx.notify();
            return;
        };
        let (tx, rx) = flume::bounded(1);
        if sftp
            .request(SftpRequest::List {
                path: path.clone(),
                reply: tx,
            })
            .is_err()
        {
            self.error = Some("SFTP unavailable".into());
            cx.notify();
            return;
        }
        self.list_gen = self.list_gen.wrapping_add(1);
        let req_gen = self.list_gen;
        self.listing = true;
        self.error = None;
        self.browse_sudo_path = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = rx.recv_async().await;
            this.update(cx, |this, cx| {
                if req_gen != this.list_gen {
                    return;
                }
                this.listing = false;
                match result {
                    Ok(Ok(entries)) => {
                        this.cwd = Some(path.clone());
                        this.path_edit = RenameEdit::new(path);
                        this.editing_path = false;
                        this.entries = entries;
                        this.clear_file_selection();
                        this.error = None;
                        this.browse_sudo_path = None;
                    }
                    Ok(Err(err)) => {
                        let msg = format!("{err:#}");
                        this.note_browse_permission_denied(&path, &msg);
                    }
                    Err(_) => {
                        this.error = Some("List cancelled".into());
                        this.browse_sudo_path = None;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_dir_local(&mut self, path: String, cx: &mut Context<Self>) {
        self.list_gen = self.list_gen.wrapping_add(1);
        let req_gen = self.list_gen;
        self.listing = true;
        self.error = None;
        cx.notify();
        let path_buf = PathBuf::from(&path);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { local_fs::list_dir(&path_buf) })
                .await;
            this.update(cx, |this, cx| {
                if req_gen != this.list_gen {
                    return;
                }
                this.listing = false;
                match result {
                    Ok(entries) => {
                        this.cwd = Some(path.clone());
                        this.path_edit = RenameEdit::new(path);
                        this.editing_path = false;
                        this.entries = entries;
                        this.clear_file_selection();
                        this.error = None;
                    }
                    Err(err) => {
                        this.error = Some(format!("{err:#}"));
                        this.editing_path = true;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_dir_docker(&mut self, path: String, cx: &mut Context<Self>) {
        let Some((_, container, sftp)) = self.focused_docker(cx) else {
            self.error = Some("Docker container unavailable".into());
            cx.notify();
            return;
        };
        if let Some(sftp) = sftp {
            let (tx, rx) = flume::bounded(1);
            if sftp
                .request(SftpRequest::DockerList {
                    container,
                    path: path.clone(),
                    reply: tx,
                })
                .is_err()
            {
                self.error = Some("SSH session unavailable".into());
                cx.notify();
                return;
            }
            self.list_gen = self.list_gen.wrapping_add(1);
            let req_gen = self.list_gen;
            self.listing = true;
            self.error = None;
            cx.notify();
            cx.spawn(async move |this, cx| {
                let result = rx.recv_async().await;
                this.update(cx, |this, cx| {
                    if req_gen != this.list_gen {
                        return;
                    }
                    this.listing = false;
                    match result {
                        Ok(Ok(entries)) => {
                            this.cwd = Some(path.clone());
                            this.path_edit = RenameEdit::new(path);
                            this.editing_path = false;
                            this.entries = entries;
                            this.clear_file_selection();
                            this.error = None;
                        }
                        Ok(Err(err)) => {
                            this.error = Some(format!("{err:#}"));
                            this.editing_path = true;
                        }
                        Err(_) => {
                            this.error = Some("List cancelled".into());
                        }
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
            return;
        }
        self.list_gen = self.list_gen.wrapping_add(1);
        let req_gen = self.list_gen;
        self.listing = true;
        self.error = None;
        cx.notify();
        let path_for_list = path.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    docker_fs::list_dir(&container, &path_for_list)
                })
                .await;
            this.update(cx, |this, cx| {
                if req_gen != this.list_gen {
                    return;
                }
                this.listing = false;
                match result {
                    Ok(entries) => {
                        this.cwd = Some(path.clone());
                        this.path_edit = RenameEdit::new(path);
                        this.editing_path = false;
                        this.entries = entries;
                        this.clear_file_selection();
                        this.error = None;
                    }
                    Err(err) => {
                        this.error = Some(format!("{err:#}"));
                        this.editing_path = true;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn go_up(&mut self, cx: &mut Context<Self>) {
        let Some(cwd) = self.cwd.clone() else {
            return;
        };
        let parent = match self.files_kind {
            Some(FilesKind::Local) => local_fs::parent_path(&cwd),
            Some(FilesKind::Docker) => docker_fs::parent_path(&cwd),
            _ => parent_remote(&cwd),
        };
        if let Some(parent) = parent {
            self.load_dir(parent, cx);
        }
    }

    fn enter_or_download(&mut self, entry: RemoteEntry, cx: &mut Context<Self>) {
        if entry.is_dir {
            self.load_dir(entry.path, cx);
            return;
        }
        match self.files_kind {
            Some(FilesKind::Sftp | FilesKind::Docker) => {
                self.begin_confirm_download_remote(entry, cx);
            }
            Some(FilesKind::Local) => {
                platform::open_path_detached(PathBuf::from(entry.path));
            }
            None => {}
        }
    }

    fn open_selected(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.primary_selected_path().cloned() else {
            return;
        };
        let Some(entry) = self.entries.iter().find(|e| e.path == path).cloned() else {
            return;
        };
        if entry.is_dir {
            self.load_dir(entry.path, cx);
            return;
        }
        match self.files_kind {
            Some(FilesKind::Sftp | FilesKind::Docker) => {
                self.begin_confirm_download_remote(entry, cx);
            }
            Some(FilesKind::Local) => {
                platform::open_path_detached(PathBuf::from(entry.path));
            }
            None => {}
        }
    }

    fn download_selected(&mut self, cx: &mut Context<Self>) {
        if !self.files_supports_transfer() {
            return;
        }
        let entries: Vec<RemoteEntry> = self
            .selected
            .iter()
            .filter_map(|path| self.entries.iter().find(|e| e.path == *path).cloned())
            .collect();
        if entries.is_empty() {
            return;
        }
        if entries.len() == 1 {
            self.begin_transfer_download(entries.into_iter().next().unwrap(), cx);
            return;
        }
        // Multi-select: start each with defaults (avoid N settings modals).
        let dest = self
            .last_download_dir
            .clone()
            .unwrap_or_else(default_download_dir);
        let dest_path = PathBuf::from(dest);
        for entry in entries {
            self.download_entry(
                entry,
                false,
                TransferOptions::default(),
                Some(dest_path.clone()),
                cx,
            );
        }
    }

    fn begin_transfer_download(&mut self, entry: RemoteEntry, cx: &mut Context<Self>) {
        let dest = self
            .last_download_dir
            .clone()
            .unwrap_or_else(default_download_dir);
        // Docker: plain `docker cp` (no remote zip / include filters).
        if self.files_kind == Some(FilesKind::Docker) {
            self.download_entry(
                entry,
                false,
                TransferOptions::default(),
                Some(PathBuf::from(dest)),
                cx,
            );
            return;
        }
        // Single remote file: no include/exclude/compress UI — go straight to Downloads.
        if !entry.is_dir {
            self.download_entry(
                entry,
                false,
                TransferOptions::default(),
                Some(PathBuf::from(dest)),
                cx,
            );
            return;
        }
        let form = TransferSettingsForm::for_download(entry, dest);
        self.prompt = Some(FilesPrompt::TransferSettings(form));
        self.start_prompt_caret_blink(cx);
        cx.notify();
    }

    fn begin_transfer_upload(
        &mut self,
        pane_id: Uuid,
        locals: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let dest = self.cwd.clone().unwrap_or_else(|| ".".into());
        // File-only payloads skip settings (folders / mixed still need filters).
        let all_files = !locals.is_empty() && locals.iter().all(|p| p.is_file());
        if all_files || self.files_kind == Some(FilesKind::Docker) {
            match self.files_kind {
                Some(FilesKind::Sftp) => {
                    let Some((_, target)) = self.focused_transfer(cx) else {
                        self.error = Some("No SSH session".into());
                        cx.notify();
                        return;
                    };
                    self.start_uploads(pane_id, target, dest, locals, TransferOptions::default(), cx);
                }
                Some(FilesKind::Docker) => {
                    let Some((_, container, sftp)) = self.focused_docker(cx) else {
                        self.error = Some("Docker container unavailable".into());
                        cx.notify();
                        return;
                    };
                    let target = if sftp.is_some() {
                        // Docker-over-SSH: must dial over SSH, never local docker.
                        match self.focused_transfer_target(cx) {
                            Some(t) => Some(t),
                            None => {
                                self.error = Some("SSH session unavailable".into());
                                cx.notify();
                                return;
                            }
                        }
                    } else {
                        None
                    };
                    self.start_uploads_docker(
                        pane_id,
                        container,
                        target,
                        dest,
                        locals,
                        cx,
                    );
                }
                _ => {
                    self.error = Some("Upload not available".into());
                    cx.notify();
                }
            }
            return;
        }
        let form = TransferSettingsForm::for_upload(pane_id, locals, dest);
        self.prompt = Some(FilesPrompt::TransferSettings(form));
        self.start_prompt_caret_blink(cx);
        cx.notify();
    }

    /// Download a remote entry. When `open_after`, skip the settings dialog, write under
    /// a temp folder, and open with the OS default app when the transfer completes.
    fn download_entry(
        &mut self,
        entry: RemoteEntry,
        open_after: bool,
        options: TransferOptions,
        dest_dir: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if self.files_kind == Some(FilesKind::Docker) {
            self.download_entry_docker(entry, open_after, dest_dir, cx);
            return;
        }
        let Some((pane_id, target)) = self.focused_transfer(cx) else {
            self.error = Some("No SSH session".into());
            cx.notify();
            return;
        };
        if open_after && entry.is_dir {
            self.error = Some("Cannot open a remote folder this way".into());
            cx.notify();
            return;
        }
        let remote = entry.path.clone();
        let name = entry.name.clone();
        let is_dir = entry.is_dir;
        let id = Uuid::new_v4();
        let cancel = transfer_cancel_flag();
        let label = name.clone();

        self.pane_transfers_mut(pane_id, cx).insert(
            0,
            TransferRow {
                id,
                label,
                direction: TransferDir::Download,
                status: TransferStatus::Queued,
                local_path: None,
                remote_path: Some(remote.clone()),
                options: options.clone(),
                used_sudo: false,
                is_dir,
                open_after,
                started_at: None,
                elapsed: None,
                bytes_done: 0,
                bytes_total: if is_dir { None } else { Some(entry.size) },
                phase: None,
                cancel: cancel.clone(),
            },
        );
        if open_after {
            cx.emit(ContextPanelEvent::Toast(
                format!("Downloading “{name}” — opens when ready").into(),
            ));
        }
        cx.notify();

        cx.spawn(async move |this, cx| {
            let local = if open_after {
                match open_cache_path(&name) {
                    Ok(p) => Some(p),
                    Err(err) => {
                        this.update(cx, |this, cx| {
                            this.fail_transfer(id, format!("Temp folder: {err:#}"));
                            cx.notify();
                        })
                        .ok();
                        return;
                    }
                }
            } else if let Some(dir) = dest_dir {
                Some(dir.join(&name))
            } else if is_dir {
                rfd::AsyncFileDialog::new()
                    .set_title("Download folder to…")
                    .pick_folder()
                    .await
                    .map(|h| h.path().join(&name))
            } else {
                rfd::AsyncFileDialog::new()
                    .set_title("Save file")
                    .set_file_name(&name)
                    .save_file()
                    .await
                    .map(|h| h.path().to_path_buf())
            };

            let Some(local) = local else {
                this.update(cx, |this, cx| {
                    this.fail_transfer(id, "Cancelled".into());
                    cx.notify();
                })
                .ok();
                return;
            };

            this.update(cx, |this, cx| {
                if let Some(row) = this.find_transfer_mut(id) {
                    row.local_path = Some(local.clone());
                    row.status = TransferStatus::Queued;
                }
                cx.notify();
            })
            .ok();

            let (progress_tx, progress_rx) = flume::bounded::<TransferProgress>(64);
            let (reply_tx, reply_rx) = flume::bounded(1);
            let job = TransferJob::Download {
                id,
                remote,
                local,
                options,
                sudo: None,
            };
            spawn_transfer_job(target, job, progress_tx, cancel, reply_tx);

            let mut progress_open = true;
            loop {
                tokio::select! {
                    p = progress_rx.recv_async(), if progress_open => {
                        match p {
                            Ok(p) => {
                                this.update(cx, |this, cx| {
                                    this.update_transfer_progress(p);
                                    Self::request_transfer_repaint(cx);
                                }).ok();
                            }
                            // Sender gone: disabling the branch keeps select! from spinning.
                            Err(_) => progress_open = false,
                        }
                    }
                    result = reply_rx.recv_async() => {
                        this.update(cx, |this, cx| {
                            if this.find_transfer(id).is_some() {
                                match result {
                                    Ok(Ok(outcome)) => {
                                        let files = if is_dir {
                                            Some(outcome.files)
                                        } else {
                                            None
                                        };
                                        this.finish_transfer(
                                            id,
                                            files,
                                            Some(outcome.bytes),
                                            outcome.saved_as,
                                            cx,
                                        );
                                    }
                                    Ok(Err(err)) => {
                                        let msg = format!("{err:#}");
                                        if msg.contains("cancelled") {
                                            this.remove_transfer_silent(id);
                                        } else {
                                            this.fail_transfer(id, msg);
                                        }
                                    }
                                    Err(_) => this.fail_transfer(id, "Transfer cancelled".into()),
                                }
                            }
                            cx.notify();
                        }).ok();
                        break;
                    }
                }
            }
        })
        .detach();
    }

    fn download_entry_docker(
        &mut self,
        entry: RemoteEntry,
        open_after: bool,
        dest_dir: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let Some((pane_id, container, sftp)) = self.focused_docker(cx) else {
            self.error = Some("Docker container unavailable".into());
            cx.notify();
            return;
        };
        let transfer_target = if sftp.is_some() {
            match self.focused_transfer_target(cx) {
                Some(t) => Some(t),
                None => {
                    // Docker-over-SSH without a dial target: never fall back to local docker.
                    self.error = Some("SSH session unavailable".into());
                    cx.notify();
                    return;
                }
            }
        } else {
            None
        };
        if open_after && entry.is_dir {
            self.error = Some("Cannot open a remote folder this way".into());
            cx.notify();
            return;
        }
        let remote = entry.path.clone();
        let name = entry.name.clone();
        let is_dir = entry.is_dir;
        let id = Uuid::new_v4();
        let cancel = transfer_cancel_flag();

        self.pane_transfers_mut(pane_id, cx).insert(
            0,
            TransferRow {
                id,
                label: name.clone(),
                direction: TransferDir::Download,
                status: TransferStatus::Queued,
                local_path: None,
                remote_path: None,
                options: TransferOptions::default(),
                used_sudo: false,
                is_dir,
                open_after,
                started_at: None,
                elapsed: None,
                bytes_done: 0,
                bytes_total: if is_dir { None } else { Some(entry.size) },
                phase: None,
                cancel: cancel.clone(),
            },
        );
        if open_after {
            cx.emit(ContextPanelEvent::Toast(
                format!("Downloading “{name}” — opens when ready").into(),
            ));
        }
        cx.notify();

        cx.spawn(async move |this, cx| {
            let local = if open_after {
                match open_cache_path(&name) {
                    Ok(p) => Some(p),
                    Err(err) => {
                        this.update(cx, |this, cx| {
                            this.fail_transfer(id, format!("Temp folder: {err:#}"));
                            cx.notify();
                        })
                        .ok();
                        return;
                    }
                }
            } else if let Some(dir) = dest_dir {
                Some(dir.join(&name))
            } else if is_dir {
                rfd::AsyncFileDialog::new()
                    .set_title("Download folder to…")
                    .pick_folder()
                    .await
                    .map(|h| h.path().join(&name))
            } else {
                rfd::AsyncFileDialog::new()
                    .set_title("Save file")
                    .set_file_name(&name)
                    .save_file()
                    .await
                    .map(|h| h.path().to_path_buf())
            };

            let Some(local) = local else {
                this.update(cx, |this, cx| {
                    this.fail_transfer(id, "Cancelled".into());
                    cx.notify();
                })
                .ok();
                return;
            };

            this.update(cx, |this, cx| {
                if let Some(row) = this.find_transfer_mut(id) {
                    row.local_path = Some(local.clone());
                    row.status = TransferStatus::Queued;
                    // Elapsed starts on the first progress tick, not while queued.
                    row.started_at = None;
                }
                cx.notify();
            })
            .ok();

            let (progress_tx, progress_rx) = flume::bounded::<TransferProgress>(64);
            let (reply_tx, reply_rx) = flume::bounded(1);

            if let Some(target) = transfer_target {
                let job = TransferJob::DockerDownload {
                    id,
                    container,
                    remote,
                    local,
                };
                spawn_transfer_job(target, job, progress_tx, cancel, reply_tx);
            } else {
                let cancel_flag = cancel.clone();
                std::thread::spawn(move || {
                    let result = docker_fs::copy_from_container(
                        &container,
                        &remote,
                        &local,
                        id,
                        progress_tx,
                        cancel_flag,
                    );
                    let _ = reply_tx.send(result);
                });
            }

            let mut progress_open = true;
            loop {
                tokio::select! {
                    p = progress_rx.recv_async(), if progress_open => {
                        match p {
                            Ok(p) => {
                                this.update(cx, |this, cx| {
                                    this.update_transfer_progress(p);
                                    Self::request_transfer_repaint(cx);
                                }).ok();
                            }
                            // Sender gone: disabling the branch keeps select! from spinning.
                            Err(_) => progress_open = false,
                        }
                    }
                    result = reply_rx.recv_async() => {
                        this.update(cx, |this, cx| {
                            if this.find_transfer(id).is_some() {
                                match result {
                                    Ok(Ok(outcome)) => {
                                        let files = if is_dir {
                                            Some(outcome.files)
                                        } else {
                                            None
                                        };
                                        this.finish_transfer(
                                            id,
                                            files,
                                            Some(outcome.bytes),
                                            outcome.saved_as,
                                            cx,
                                        );
                                    }
                                    Ok(Err(err)) => {
                                        let msg = format!("{err:#}");
                                        if msg.contains("cancelled") {
                                            this.remove_transfer_silent(id);
                                        } else {
                                            this.fail_transfer(id, msg);
                                        }
                                    }
                                    Err(_) => this.fail_transfer(id, "Transfer cancelled".into()),
                                }
                            }
                            cx.notify();
                        }).ok();
                        break;
                    }
                }
            }
        })
        .detach();
    }

    fn upload_file(&mut self, cx: &mut Context<Self>) {
        if !self.files_supports_transfer() {
            return;
        }
        let Some(_cwd) = self.cwd.clone() else {
            self.error = Some("Open a remote folder first".into());
            cx.notify();
            return;
        };
        let pane_id = match self.files_kind {
            Some(FilesKind::Sftp) => {
                let Some((pane_id, _)) = self.focused_sftp(cx) else {
                    self.error = Some("No SSH session".into());
                    cx.notify();
                    return;
                };
                pane_id
            }
            Some(FilesKind::Docker) => {
                let Some((pane_id, _)) = self.focused_docker_container(cx) else {
                    self.error = Some("Docker container unavailable".into());
                    cx.notify();
                    return;
                };
                pane_id
            }
            _ => return,
        };

        cx.spawn(async move |this, cx| {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("Upload files to remote")
                .pick_files()
                .await;
            let Some(handles) = picked else {
                return;
            };
            if handles.is_empty() {
                return;
            }
            let locals: Vec<PathBuf> = handles.into_iter().map(|h| h.path().to_path_buf()).collect();
            this.update(cx, |this, cx| {
                this.begin_transfer_upload(pane_id, locals, cx);
            })
            .ok();
        })
        .detach();
    }

    fn upload_folder(&mut self, cx: &mut Context<Self>) {
        if !self.files_supports_transfer() {
            return;
        }
        let Some(_cwd) = self.cwd.clone() else {
            self.error = Some("Open a remote folder first".into());
            cx.notify();
            return;
        };
        let pane_id = match self.files_kind {
            Some(FilesKind::Sftp) => {
                let Some((pane_id, _)) = self.focused_sftp(cx) else {
                    self.error = Some("No SSH session".into());
                    cx.notify();
                    return;
                };
                pane_id
            }
            Some(FilesKind::Docker) => {
                let Some((pane_id, _)) = self.focused_docker_container(cx) else {
                    self.error = Some("Docker container unavailable".into());
                    cx.notify();
                    return;
                };
                pane_id
            }
            _ => return,
        };

        cx.spawn(async move |this, cx| {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("Upload folder to remote")
                .pick_folder()
                .await;
            let Some(handle) = picked else {
                return;
            };
            this.update(cx, |this, cx| {
                this.begin_transfer_upload(
                    pane_id,
                    vec![handle.path().to_path_buf()],
                    cx,
                );
            })
            .ok();
        })
        .detach();
    }

    fn start_uploads(
        &mut self,
        pane_id: Uuid,
        target: TransferTarget,
        remote_dir: String,
        locals: Vec<PathBuf>,
        options: TransferOptions,
        cx: &mut Context<Self>,
    ) {
        for local in locals {
            self.start_one_upload(
                pane_id,
                target.clone(),
                remote_dir.clone(),
                local,
                options.clone(),
                cx,
            );
        }
    }

    fn start_one_upload(
        &mut self,
        pane_id: Uuid,
        target: TransferTarget,
        remote_dir: String,
        local: PathBuf,
        options: TransferOptions,
        cx: &mut Context<Self>,
    ) {
        let id = Uuid::new_v4();
        let base_name = local
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| local.display().to_string());
        let label = base_name;
        let is_dir = local.is_dir();
        let cancel = transfer_cancel_flag();

        self.pane_transfers_mut(pane_id, cx).insert(
            0,
            TransferRow {
                id,
                label,
                direction: TransferDir::Upload,
                status: TransferStatus::Queued,
                local_path: Some(local.clone()),
                remote_path: Some(remote_dir.clone()),
                options: options.clone(),
                used_sudo: false,
                is_dir,
                open_after: false,
                started_at: None,
                elapsed: None,
                bytes_done: 0,
                bytes_total: None,
                phase: None,
                cancel: cancel.clone(),
            },
        );
        cx.notify();

        cx.spawn(async move |this, cx| {
            let (progress_tx, progress_rx) = flume::bounded::<TransferProgress>(64);
            let (reply_tx, reply_rx) = flume::bounded(1);
            let job = TransferJob::Upload {
                id,
                local,
                remote_dir,
                options,
                sudo: None,
            };
            spawn_transfer_job(target, job, progress_tx, cancel, reply_tx);

            let mut progress_open = true;
            loop {
                tokio::select! {
                    p = progress_rx.recv_async(), if progress_open => {
                        match p {
                            Ok(p) => {
                                this.update(cx, |this, cx| {
                                    this.update_transfer_progress(p);
                                    Self::request_transfer_repaint(cx);
                                }).ok();
                            }
                            // Sender gone: disabling the branch keeps select! from spinning.
                            Err(_) => progress_open = false,
                        }
                    }
                    result = reply_rx.recv_async() => {
                        this.update(cx, |this, cx| {
                            if this.find_transfer(id).is_some() {
                                match result {
                                    Ok(Ok(outcome)) => {
                                        let files = if is_dir {
                                            Some(outcome.files)
                                        } else {
                                            None
                                        };
                                        this.finish_transfer(
                                            id,
                                            files,
                                            Some(outcome.bytes),
                                            outcome.saved_as,
                                            cx,
                                        );
                                        if let Some(cwd) = this.cwd.clone() {
                                            this.load_dir(cwd, cx);
                                        }
                                    }
                                    Ok(Err(err)) => {
                                        let msg = format!("{err:#}");
                                        if msg.contains("cancelled") {
                                            this.remove_transfer_silent(id);
                                        } else {
                                            this.fail_transfer(id, msg);
                                        }
                                    }
                                    Err(_) => this.fail_transfer(id, "Transfer cancelled".into()),
                                }
                            }
                            cx.notify();
                        }).ok();
                        break;
                    }
                }
            }
        })
        .detach();
    }

    fn start_uploads_docker(
        &mut self,
        pane_id: Uuid,
        container: String,
        target: Option<TransferTarget>,
        remote_dir: String,
        locals: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        for local in locals {
            self.start_one_upload_docker(
                pane_id,
                container.clone(),
                target.clone(),
                remote_dir.clone(),
                local,
                cx,
            );
        }
    }

    fn start_one_upload_docker(
        &mut self,
        pane_id: Uuid,
        container: String,
        transfer_target: Option<TransferTarget>,
        remote_dir: String,
        local: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let id = Uuid::new_v4();
        let base_name = local
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| local.display().to_string());
        let is_dir = local.is_dir();
        let cancel = transfer_cancel_flag();

        self.pane_transfers_mut(pane_id, cx).insert(
            0,
            TransferRow {
                id,
                label: base_name,
                direction: TransferDir::Upload,
                status: TransferStatus::Queued,
                local_path: Some(local.clone()),
                remote_path: None,
                options: TransferOptions::default(),
                used_sudo: false,
                is_dir,
                open_after: false,
                started_at: None,
                elapsed: None,
                bytes_done: 0,
                bytes_total: None,
                phase: None,
                cancel: cancel.clone(),
            },
        );
        cx.notify();

        cx.spawn(async move |this, cx| {
            let (progress_tx, progress_rx) = flume::bounded::<TransferProgress>(64);
            let (reply_tx, reply_rx) = flume::bounded(1);
            if let Some(target) = transfer_target {
                let job = TransferJob::DockerUpload {
                    id,
                    container,
                    local,
                    remote_dir,
                };
                spawn_transfer_job(target, job, progress_tx, cancel, reply_tx);
            } else {
                let cancel_flag = cancel.clone();
                std::thread::spawn(move || {
                    let result = docker_fs::copy_to_container(
                        &container,
                        &local,
                        &remote_dir,
                        id,
                        progress_tx,
                        cancel_flag,
                    );
                    let _ = reply_tx.send(result);
                });
            }

            let mut progress_open = true;
            loop {
                tokio::select! {
                    p = progress_rx.recv_async(), if progress_open => {
                        match p {
                            Ok(p) => {
                                this.update(cx, |this, cx| {
                                    this.update_transfer_progress(p);
                                    Self::request_transfer_repaint(cx);
                                }).ok();
                            }
                            // Sender gone: disabling the branch keeps select! from spinning.
                            Err(_) => progress_open = false,
                        }
                    }
                    result = reply_rx.recv_async() => {
                        this.update(cx, |this, cx| {
                            if this.find_transfer(id).is_some() {
                                match result {
                                    Ok(Ok(outcome)) => {
                                        let files = if is_dir {
                                            Some(outcome.files)
                                        } else {
                                            None
                                        };
                                        this.finish_transfer(
                                            id,
                                            files,
                                            Some(outcome.bytes),
                                            outcome.saved_as,
                                            cx,
                                        );
                                        if let Some(cwd) = this.cwd.clone() {
                                            this.load_dir(cwd, cx);
                                        }
                                    }
                                    Ok(Err(err)) => {
                                        let msg = format!("{err:#}");
                                        if msg.contains("cancelled") {
                                            this.remove_transfer_silent(id);
                                        } else {
                                            this.fail_transfer(id, msg);
                                        }
                                    }
                                    Err(_) => this.fail_transfer(id, "Transfer cancelled".into()),
                                }
                            }
                            cx.notify();
                        }).ok();
                        break;
                    }
                }
            }
        })
        .detach();
    }

    fn update_transfer_progress(&mut self, p: TransferProgress) {
        if let Some(row) = self.find_transfer_mut(p.id) {
            let (prev_files, prev_total) = match &row.status {
                TransferStatus::Running {
                    files_done,
                    files_total,
                    ..
                } => (*files_done, *files_total),
                TransferStatus::Queued | TransferStatus::Failed(_) => (None, None),
                TransferStatus::Done { files } => (*files, *files),
            };
            // First progress = left the queue and the worker is actually running this job.
            if row.started_at.is_none() {
                row.started_at = Some(std::time::Instant::now());
            }
            row.status = TransferStatus::Running {
                done: p.done,
                total: p.total.or(row.bytes_total),
                files_done: p.files_done.or(prev_files),
                files_total: p.files_total.or(prev_total),
            };
            if let Some(b) = p.overall_done {
                row.bytes_done = b;
            } else if !row.is_dir {
                row.bytes_done = p.done;
            }
            if let Some(t) = p.overall_total {
                row.bytes_total = Some(t);
            } else if let Some(t) = p.total {
                row.bytes_total = Some(t);
            }
            if let Some(label) = p.label {
                row.label = label;
            }
            if let Some(path) = p.local_path {
                row.local_path = Some(path);
                row.is_dir = false;
            }
            // `None` clears a prior coarse phase once real SFTP ticks arrive.
            row.phase = p.phase;
        }
    }

    /// Progress ticks arrive per 64 KiB chunk (up to hundreds/sec per job). Repainting on
    /// every tick would burn the UI thread once several transfers run in parallel, so coalesce
    /// them to ~10 fps; the final state always comes from the reply path.
    fn request_transfer_repaint(cx: &mut Context<Self>) {
        const REPAINT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
        let now = std::time::Instant::now();
        if let Some(last) = *TRANSFER_REPAINT_AT.lock() {
            if now.duration_since(last) < REPAINT_INTERVAL {
                return;
            }
        }
        *TRANSFER_REPAINT_AT.lock() = Some(now);
        cx.notify();
    }

    fn finish_transfer(
        &mut self,
        id: Uuid,
        files: Option<u32>,
        bytes: Option<u64>,
        saved_as: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let mut open_path: Option<PathBuf> = None;
        let mut toast: Option<String> = None;
        if let Some(row) = self.find_transfer_mut(id) {
            let files = files.or_else(|| match &row.status {
                TransferStatus::Running { files_done, .. } if row.is_dir => *files_done,
                _ => None,
            });
            if let Some(b) = bytes {
                row.bytes_done = b;
                if row.bytes_total.is_none() {
                    row.bytes_total = Some(b);
                }
            }
            if let Some(path) = saved_as {
                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                    row.label = name.to_string();
                }
                row.local_path = Some(path);
                row.is_dir = false;
            }
            row.elapsed = Some(
                row.started_at
                    .map(|t| t.elapsed())
                    .unwrap_or_default(),
            );
            row.phase = None;
            if row.open_after {
                open_path = row.local_path.clone();
            } else if matches!(row.direction, TransferDir::Download) {
                let where_to = row
                    .local_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| row.label.clone());
                toast = Some(format!("Downloaded · {where_to}"));
            }
            row.status = TransferStatus::Done { files };
        }
        self.trim_scope_history_for_id(id);
        self.flush_transfer_history();
        if let Some(path) = open_path {
            platform::open_path_detached(path);
        }
        if let Some(msg) = toast {
            cx.emit(ContextPanelEvent::Toast(msg.into()));
        }
    }

    fn fail_transfer(&mut self, id: Uuid, msg: String) {
        if let Some(row) = self.find_transfer_mut(id) {
            row.elapsed = row.started_at.map(|t| t.elapsed());
            row.phase = None;
            row.status = TransferStatus::Failed(msg);
        }
        self.trim_scope_history_for_id(id);
        self.flush_transfer_history();
    }

    /// Drop oldest finished rows past [`MAX_PER_SCOPE`] in the scope that owns `id`.
    fn trim_scope_history_for_id(&mut self, id: Uuid) {
        let Some(scope) = self
            .transfers_by_scope
            .iter()
            .find(|(_, rows)| rows.iter().any(|r| r.id == id))
            .map(|(s, _)| s.clone())
        else {
            return;
        };
        let Some(rows) = self.transfers_by_scope.get_mut(&scope) else {
            return;
        };
        let max = crate::model::transfer_history::MAX_PER_SCOPE;
        while rows.len() > max {
            let Some(idx) = rows.iter().rposition(|r| {
                matches!(
                    r.status,
                    TransferStatus::Done { .. } | TransferStatus::Failed(_)
                )
            }) else {
                break;
            };
            rows.remove(idx);
        }
    }

    fn transfer_can_retry_sudo(row: &TransferRow) -> bool {
        if row.remote_path.is_none() || row.local_path.is_none() {
            return false;
        }
        match &row.status {
            TransferStatus::Failed(msg) => {
                crate::session::sudo_transfer::looks_like_permission_denied(msg)
                    || (row.used_sudo
                        && crate::session::sudo_transfer::looks_like_sudo_auth_failure(msg))
            }
            _ => false,
        }
    }

    fn browse_can_retry_sudo(&self) -> bool {
        self.files_kind == Some(FilesKind::Sftp)
            && self.browse_sudo_path.is_some()
            && self.error.as_ref().is_some_and(|msg| {
                crate::session::sudo_transfer::looks_like_permission_denied(msg)
                    || crate::session::sudo_transfer::looks_like_sudo_auth_failure(msg)
            })
    }

    fn note_browse_permission_denied(&mut self, path: &str, msg: &str) {
        self.error = Some(msg.to_string());
        self.editing_path = true;
        if self.files_kind == Some(FilesKind::Sftp)
            && (crate::session::sudo_transfer::looks_like_permission_denied(msg)
                || crate::session::sudo_transfer::looks_like_sudo_auth_failure(msg))
        {
            self.browse_sudo_path = Some(path.to_string());
        } else {
            self.browse_sudo_path = None;
        }
    }

    fn focused_ssh_user(&self, cx: &App) -> Option<String> {
        let pane = self.tabs.read(cx).active_tab()?.focused_pane()?;
        Some(pane.ssh_transfer_target.as_ref()?.user.clone())
    }

    fn focused_session_passwords(&self, cx: &App) -> (Option<String>, Option<String>) {
        let Some(pane) = self.tabs.read(cx).active_tab().and_then(|t| t.focused_pane()) else {
            return (None, None);
        };
        (pane.session_password.clone(), pane.session_sudo_password.clone())
    }

    fn set_session_sudo_password(&self, password: Option<String>, cx: &mut Context<Self>) {
        let Some(pane_id) = self.bound_pane.or_else(|| {
            self.tabs
                .read(cx)
                .active_tab()
                .map(|t| t.focused)
        }) else {
            return;
        };
        self.tabs.update(cx, |tabs, _| {
            for tab in &mut tabs.tabs {
                if let Some(pane) = tab.panes.get_mut(&pane_id) {
                    pane.session_sudo_password = password;
                    break;
                }
            }
        });
    }

    /// Permission denied → Retry with sudo (prompt or reuse session sudo password).
    fn begin_retry_with_sudo(
        &mut self,
        id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.transfer_menu = None;
        let Some(row) = self.find_transfer(id) else {
            return;
        };
        if !Self::transfer_can_retry_sudo(row) {
            return;
        }
        self.begin_sudo_prompt(SudoPromptTarget::Transfer(id), window, cx);
    }

    fn begin_browse_retry_with_sudo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.browse_sudo_path.clone() else {
            return;
        };
        if !self.browse_can_retry_sudo() {
            return;
        }
        self.begin_sudo_prompt(SudoPromptTarget::Browse(path), window, cx);
    }

    fn begin_sudo_prompt(
        &mut self,
        target: SudoPromptTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (_, session_sudo) = self.focused_session_passwords(cx);
        if let Some(pw) = session_sudo.filter(|p| !p.is_empty()) {
            let mode = crate::session::sudo_transfer::SudoMode::Password(pw);
            match target {
                SudoPromptTarget::Transfer(id) => self.spawn_elevated_retry(id, mode, cx),
                SudoPromptTarget::Browse(path) => self.spawn_browse_with_sudo(path, mode, cx),
            }
            return;
        }
        let (session_pw, _) = self.focused_session_passwords(cx);
        let has_session_password = session_pw.as_ref().is_some_and(|p| !p.is_empty());
        let user = self
            .focused_ssh_user(cx)
            .unwrap_or_else(|| "user".into());
        self.prompt = Some(FilesPrompt::SudoPassword {
            target,
            edit: RenameEdit::new(""),
            use_session_password: has_session_password,
            has_session_password,
            user,
            error: None,
        });
        self.start_prompt_caret_blink(cx);
        self.focus_handle.focus(window);
        cx.notify();
    }

    fn spawn_browse_with_sudo(
        &mut self,
        path: String,
        mode: crate::session::sudo_transfer::SudoMode,
        cx: &mut Context<Self>,
    ) {
        let Some((_, sftp)) = self.focused_sftp(cx) else {
            self.error = Some("No SSH session".into());
            cx.notify();
            return;
        };
        let password_for_memory = match &mode {
            crate::session::sudo_transfer::SudoMode::Password(p) if !p.is_empty() => {
                Some(p.clone())
            }
            _ => None,
        };
        let (tx, rx) = flume::bounded(1);
        if sftp
            .request(SftpRequest::SudoResolvePath {
                path: path.clone(),
                mode: mode.clone(),
                reply: tx,
            })
            .is_err()
        {
            self.error = Some("SFTP unavailable".into());
            cx.notify();
            return;
        }
        self.list_gen = self.list_gen.wrapping_add(1);
        let req_gen = self.list_gen;
        self.listing = true;
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let resolved = rx.recv_async().await;
            this.update(cx, |this, cx| {
                if req_gen != this.list_gen {
                    return;
                }
                match resolved {
                    Ok(Ok(ResolvedPath::Dir(dir))) => {
                        this.load_dir_sftp_sudo(dir, mode, password_for_memory, cx);
                    }
                    Ok(Ok(ResolvedPath::File(entry))) => {
                        this.listing = false;
                        if let Some(pw) = password_for_memory {
                            this.set_session_sudo_password(Some(pw), cx);
                        }
                        this.browse_sudo_path = None;
                        this.error = None;
                        // Elevated download: confirm, then transfer will offer sudo on fail
                        // if needed — seed session sudo so Retry is one click.
                        this.begin_confirm_download_remote(entry, cx);
                    }
                    Ok(Err(msg)) => {
                        this.listing = false;
                        if crate::session::sudo_transfer::looks_like_sudo_auth_failure(&msg) {
                            this.set_session_sudo_password(None, cx);
                            this.note_browse_permission_denied(&path, &msg);
                            let (session_pw, _) = this.focused_session_passwords(cx);
                            let has_session_password =
                                session_pw.as_ref().is_some_and(|p| !p.is_empty());
                            let user = this
                                .focused_ssh_user(cx)
                                .unwrap_or_else(|| "user".into());
                            this.prompt = Some(FilesPrompt::SudoPassword {
                                target: SudoPromptTarget::Browse(path),
                                edit: RenameEdit::new(""),
                                use_session_password: false,
                                has_session_password,
                                user,
                                error: Some(msg),
                            });
                            this.start_prompt_caret_blink(cx);
                        } else {
                            this.note_browse_permission_denied(&path, &msg);
                        }
                        cx.notify();
                    }
                    Err(_) => {
                        this.listing = false;
                        this.error = Some("Path check cancelled".into());
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn load_dir_sftp_sudo(
        &mut self,
        path: String,
        mode: crate::session::sudo_transfer::SudoMode,
        password_for_memory: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some((_, sftp)) = self.focused_sftp(cx) else {
            self.listing = false;
            self.error = Some("No SSH session".into());
            cx.notify();
            return;
        };
        let (tx, rx) = flume::bounded(1);
        if sftp
            .request(SftpRequest::SudoList {
                path: path.clone(),
                mode,
                reply: tx,
            })
            .is_err()
        {
            self.listing = false;
            self.error = Some("SFTP unavailable".into());
            cx.notify();
            return;
        }
        self.list_gen = self.list_gen.wrapping_add(1);
        let req_gen = self.list_gen;
        self.listing = true;
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = rx.recv_async().await;
            this.update(cx, |this, cx| {
                if req_gen != this.list_gen {
                    return;
                }
                this.listing = false;
                match result {
                    Ok(Ok(entries)) => {
                        if let Some(pw) = password_for_memory {
                            this.set_session_sudo_password(Some(pw), cx);
                        }
                        this.cwd = Some(path.clone());
                        this.path_edit = RenameEdit::new(path);
                        this.editing_path = false;
                        this.entries = entries;
                        this.clear_file_selection();
                        this.error = None;
                        this.browse_sudo_path = None;
                    }
                    Ok(Err(err)) => {
                        let msg = format!("{err:#}");
                        if crate::session::sudo_transfer::looks_like_sudo_auth_failure(&msg) {
                            this.set_session_sudo_password(None, cx);
                        }
                        this.note_browse_permission_denied(&path, &msg);
                    }
                    Err(_) => {
                        this.error = Some("List cancelled".into());
                        this.browse_sudo_path = None;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn spawn_elevated_retry(
        &mut self,
        id: Uuid,
        mode: crate::session::sudo_transfer::SudoMode,
        cx: &mut Context<Self>,
    ) {
        let Some((pane_id, target)) = self.focused_transfer(cx) else {
            self.error = Some("No SSH session".into());
            cx.notify();
            return;
        };
        let Some(row) = self.find_transfer(id) else {
            return;
        };
        let Some(remote) = row.remote_path.clone() else {
            return;
        };
        let Some(local) = row.local_path.clone() else {
            return;
        };
        let direction = row.direction;
        let options = row.options.clone();
        let is_dir = row.is_dir;
        let password_for_memory = match &mode {
            crate::session::sudo_transfer::SudoMode::Password(p) if !p.is_empty() => {
                Some(p.clone())
            }
            _ => None,
        };

        let cancel = transfer_cancel_flag();
        if let Some(row) = self.find_transfer_mut(id) {
            row.cancel
                .store(true, std::sync::atomic::Ordering::SeqCst);
            row.cancel = cancel.clone();
            row.used_sudo = true;
            row.status = TransferStatus::Queued;
            row.started_at = None;
            row.elapsed = None;
            row.bytes_done = 0;
            row.phase = None;
        }
        let _ = pane_id;
        cx.notify();

        let job = match direction {
            TransferDir::Download => TransferJob::Download {
                id,
                remote,
                local,
                options,
                sudo: Some(mode),
            },
            TransferDir::Upload => TransferJob::Upload {
                id,
                local,
                remote_dir: remote,
                options,
                sudo: Some(mode),
            },
        };

        cx.spawn(async move |this, cx| {
            let (progress_tx, progress_rx) = flume::bounded::<TransferProgress>(64);
            let (reply_tx, reply_rx) = flume::bounded(1);
            spawn_transfer_job(target, job, progress_tx, cancel, reply_tx);

            let mut progress_open = true;
            loop {
                tokio::select! {
                    p = progress_rx.recv_async(), if progress_open => {
                        match p {
                            Ok(p) => {
                                this.update(cx, |this, cx| {
                                    this.update_transfer_progress(p);
                                    Self::request_transfer_repaint(cx);
                                }).ok();
                            }
                            Err(_) => progress_open = false,
                        }
                    }
                    result = reply_rx.recv_async() => {
                        this.update(cx, |this, cx| {
                            if this.find_transfer(id).is_some() {
                                match result {
                                    Ok(Ok(outcome)) => {
                                        if let Some(pw) = password_for_memory {
                                            this.set_session_sudo_password(Some(pw), cx);
                                        }
                                        let files = if is_dir {
                                            Some(outcome.files)
                                        } else {
                                            None
                                        };
                                        this.finish_transfer(
                                            id,
                                            files,
                                            Some(outcome.bytes),
                                            outcome.saved_as,
                                            cx,
                                        );
                                        if matches!(direction, TransferDir::Upload) {
                                            if let Some(cwd) = this.cwd.clone() {
                                                this.load_dir(cwd, cx);
                                            }
                                        }
                                    }
                                    Ok(Err(err)) => {
                                        let msg = format!("{err:#}");
                                        if msg.contains("cancelled") {
                                            this.remove_transfer_silent(id);
                                        } else if crate::session::sudo_transfer::looks_like_sudo_auth_failure(&msg)
                                        {
                                            this.set_session_sudo_password(None, cx);
                                            this.fail_transfer(id, msg.clone());
                                            let (session_pw, _) = this.focused_session_passwords(cx);
                                            let has_session_password =
                                                session_pw.as_ref().is_some_and(|p| !p.is_empty());
                                            let user = this
                                                .focused_ssh_user(cx)
                                                .unwrap_or_else(|| "user".into());
                                            this.prompt = Some(FilesPrompt::SudoPassword {
                                                target: SudoPromptTarget::Transfer(id),
                                                edit: RenameEdit::new(""),
                                                use_session_password: false,
                                                has_session_password,
                                                user,
                                                error: Some(msg),
                                            });
                                            this.start_prompt_caret_blink(cx);
                                        } else {
                                            this.fail_transfer(id, msg);
                                        }
                                    }
                                    Err(_) => this.fail_transfer(id, "Transfer cancelled".into()),
                                }
                            }
                            cx.notify();
                        }).ok();
                        break;
                    }
                }
            }
        })
        .detach();
    }

    fn remove_transfer(&mut self, id: Uuid) {
        if let Some(row) = self.find_transfer(id) {
            row.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        self.remove_transfer_silent(id);
    }

    fn remove_transfer_silent(&mut self, id: Uuid) {
        for rows in self.transfers_by_scope.values_mut() {
            rows.retain(|t| t.id != id);
        }
        if self.transfer_menu.as_ref().is_some_and(|m| m.id == id) {
            self.transfer_menu = None;
        }
        self.flush_transfer_history();
    }

    fn clear_transfers(&mut self) {
        let Some(scope) = self.bound_transfer_scope.clone() else {
            return;
        };
        if let Some(rows) = self.transfers_by_scope.get_mut(&scope) {
            for row in rows.iter() {
                row.cancel
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            rows.clear();
        }
        self.transfer_menu = None;
        self.flush_transfer_history();
    }

    fn reveal_transfer(&self, id: Uuid) {
        let Some(path) = self.find_transfer(id).and_then(|t| t.local_path.as_ref()) else {
            return;
        };
        let _ = platform::reveal_in_file_manager(path);
    }

    fn begin_new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cwd.is_none() {
            self.error = Some("Open a folder first".into());
            cx.notify();
            return;
        }
        self.entry_menu = None;
        self.prompt = Some(FilesPrompt::NewFolder {
            edit: RenameEdit::new("New folder"),
        });
        self.start_prompt_caret_blink(cx);
        self.focus_handle.focus(window);
        cx.notify();
    }

    fn begin_rename_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.primary_selected_path().cloned() else {
            return;
        };
        let Some(entry) = self.entries.iter().find(|e| e.path == path) else {
            return;
        };
        self.entry_menu = None;
        self.prompt = Some(FilesPrompt::Rename {
            path: entry.path.clone(),
            is_dir: entry.is_dir,
            edit: RenameEdit::new(entry.name.clone()),
        });
        self.start_prompt_caret_blink(cx);
        self.focus_handle.focus(window);
        cx.notify();
    }

    fn begin_chmod_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.primary_selected_path().cloned() else {
            return;
        };
        self.entry_menu = None;
        self.prompt = Some(FilesPrompt::Chmod {
            path,
            edit: RenameEdit::new("755"),
        });
        self.start_prompt_caret_blink(cx);
        self.focus_handle.focus(window);
        cx.notify();
    }

    fn begin_delete_selected(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.primary_selected_path().cloned() else {
            return;
        };
        let Some(entry) = self.entries.iter().find(|e| e.path == path) else {
            return;
        };
        self.entry_menu = None;
        self._prompt_caret_blink = None;
        self.prompt = Some(FilesPrompt::ConfirmDelete {
            path: entry.path.clone(),
            is_dir: entry.is_dir,
            name: entry.name.clone(),
        });
        cx.notify();
    }

    /// Compress the entry under the context menu (single item; no multi-select).
    fn start_compress(&mut self, path: String, format: CompressFormat, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.iter().find(|e| e.path == path) else {
            return;
        };
        if entry.is_dir && !format.allows_dir() {
            self.error = Some("Gzip only supports a single file".into());
            cx.notify();
            return;
        }
        let name = entry.name.clone();
        self.entry_menu = None;
        cx.emit(ContextPanelEvent::Toast(format!(
            "Compressing “{name}” as {}…",
            format.label()
        ).into()));

        match self.files_kind {
            Some(FilesKind::Local) => {
                let src = PathBuf::from(&path);
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn(async move { compress::compress_local(&src, format) })
                        .await;
                    this.update(cx, |this, cx| {
                        match result {
                            Ok(dest) => {
                                let created = dest
                                    .file_name()
                                    .map(|s| s.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| dest.display().to_string());
                                cx.emit(ContextPanelEvent::Toast(format!(
                                    "Created {created}"
                                ).into()));
                                if let Some(cwd) = this.cwd.clone() {
                                    this.load_dir(cwd, cx);
                                }
                            }
                            Err(err) => {
                                this.error = Some(format!("{err:#}"));
                                cx.emit(ContextPanelEvent::Toast(format!(
                                    "Compress failed: {err:#}"
                                ).into()));
                            }
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            Some(FilesKind::Sftp) => {
                let Some((_, sftp)) = self.focused_sftp(cx) else {
                    self.error = Some("SFTP unavailable".into());
                    cx.notify();
                    return;
                };
                let (tx, rx) = flume::bounded(1);
                if sftp
                    .request(SftpRequest::Compress {
                        path: path.clone(),
                        format,
                        reply: tx,
                    })
                    .is_err()
                {
                    self.error = Some("SSH session unavailable".into());
                    cx.notify();
                    return;
                }
                cx.spawn(async move |this, cx| {
                    let result = rx.recv_async().await;
                    this.update(cx, |this, cx| {
                        match result {
                            Ok(Ok(dest)) => {
                                let created = dest.rsplit('/').next().unwrap_or(&dest);
                                cx.emit(ContextPanelEvent::Toast(format!(
                                    "Created {created}"
                                ).into()));
                                if let Some(cwd) = this.cwd.clone() {
                                    this.load_dir(cwd, cx);
                                }
                            }
                            Ok(Err(err)) => {
                                this.error = Some(format!("{err:#}"));
                                cx.emit(ContextPanelEvent::Toast(format!(
                                    "Compress failed: {err:#}"
                                ).into()));
                            }
                            Err(_) => {
                                this.error = Some("Compress cancelled".into());
                            }
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            Some(FilesKind::Docker) => {
                let Some((_, container, sftp)) = self.focused_docker(cx) else {
                    self.error = Some("Docker session unavailable".into());
                    cx.notify();
                    return;
                };
                if let Some(sftp) = sftp {
                    let (tx, rx) = flume::bounded(1);
                    if sftp
                        .request(SftpRequest::DockerCompress {
                            container,
                            path: path.clone(),
                            format,
                            reply: tx,
                        })
                        .is_err()
                    {
                        self.error = Some("SSH session unavailable".into());
                        cx.notify();
                        return;
                    }
                    cx.spawn(async move |this, cx| {
                        let result = rx.recv_async().await;
                        this.update(cx, |this, cx| {
                            match result {
                                Ok(Ok(dest)) => {
                                    let created = dest.rsplit('/').next().unwrap_or(&dest);
                                    cx.emit(ContextPanelEvent::Toast(format!(
                                        "Created {created}"
                                    ).into()));
                                    if let Some(cwd) = this.cwd.clone() {
                                        this.load_dir(cwd, cx);
                                    }
                                }
                                Ok(Err(err)) => {
                                    this.error = Some(format!("{err:#}"));
                                    cx.emit(ContextPanelEvent::Toast(format!(
                                        "Compress failed: {err:#}"
                                    ).into()));
                                }
                                Err(_) => {
                                    this.error = Some("Compress cancelled".into());
                                }
                            }
                            cx.notify();
                        })
                        .ok();
                    })
                    .detach();
                    return;
                }
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn(async move {
                            compress::compress_docker_local(&container, &path, format)
                        })
                        .await;
                    this.update(cx, |this, cx| {
                        match result {
                            Ok(dest) => {
                                let created = dest.rsplit('/').next().unwrap_or(&dest);
                                cx.emit(ContextPanelEvent::Toast(format!(
                                    "Created {created}"
                                ).into()));
                                if let Some(cwd) = this.cwd.clone() {
                                    this.load_dir(cwd, cx);
                                }
                            }
                            Err(err) => {
                                this.error = Some(format!("{err:#}"));
                                cx.emit(ContextPanelEvent::Toast(format!(
                                    "Compress failed: {err:#}"
                                ).into()));
                            }
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            None => {}
        }
    }

    fn start_prompt_caret_blink(&mut self, cx: &mut Context<Self>) {
        self._prompt_caret_blink = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(530))
                    .await;
                let keep = this
                    .update(cx, |this, cx| {
                        if let Some(edit) = this.prompt_edit_mut() {
                            edit.caret_visible = !edit.caret_visible;
                            cx.notify();
                            true
                        } else if this.editing_path {
                            this.path_edit.caret_visible = !this.path_edit.caret_visible;
                            cx.notify();
                            true
                        } else if this.editing_search {
                            this.search_edit.caret_visible = !this.search_edit.caret_visible;
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        }));
    }

    fn begin_path_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cwd.is_none() && self.path_edit.text.is_empty() {
            return;
        }
        self.editing_search = false;
        self.editing_path = true;
        self.entry_menu = None;
        self.transfer_menu = None;
        self.path_bar_menu = None;
        if self.path_edit.text.is_empty() {
            if let Some(cwd) = self.cwd.clone() {
                self.path_edit = RenameEdit::new(cwd);
            }
        }
        self.path_edit.select_all();
        self.start_prompt_caret_blink(cx);
        self.focus_handle.focus(window);
        cx.notify();
    }

    /// Right-click: enter edit (no select-all) and show Cut/Copy/Paste menu.
    fn open_path_bar_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.cwd.is_none() && self.path_edit.text.is_empty() {
            return;
        }
        self.editing_search = false;
        self.entry_menu = None;
        self.transfer_menu = None;
        if !self.editing_path {
            self.editing_path = true;
            if self.path_edit.text.is_empty() {
                if let Some(cwd) = self.cwd.clone() {
                    self.path_edit = RenameEdit::new(cwd);
                }
            }
            self.path_edit.caret_visible = true;
            self.start_prompt_caret_blink(cx);
            self.focus_handle.focus(window);
        }
        self.path_bar_menu = Some(PathBarMenu { position });
        cx.notify();
    }

    fn path_clipboard_text(&self) -> String {
        if self.path_edit.has_selection() {
            self.path_edit.selected_text()
        } else {
            self.path_edit.text.clone()
        }
    }

    fn path_bar_cut(&mut self, cx: &mut Context<Self>) {
        let text = self.path_clipboard_text();
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
        if self.path_edit.has_selection() {
            self.path_edit.delete_selection();
        } else {
            self.path_edit.text.clear();
            self.path_edit.cursor = 0;
            self.path_edit.anchor = 0;
        }
        self.path_bar_menu = None;
        cx.notify();
    }

    fn path_bar_copy(&mut self, cx: &mut Context<Self>) {
        let text = self.path_clipboard_text();
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
        self.path_bar_menu = None;
        cx.notify();
    }

    fn path_bar_paste(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
            let cleaned = text.replace('\r', "").replace('\n', "");
            if !cleaned.is_empty() {
                self.path_edit.insert(&cleaned);
            }
        }
        self.path_bar_menu = None;
        cx.notify();
    }

    fn path_bar_select_all(&mut self, cx: &mut Context<Self>) {
        self.path_edit.select_all();
        self.path_bar_menu = None;
        cx.notify();
    }

    fn path_bar_copy_cwd(&mut self, cx: &mut Context<Self>) {
        let text = self
            .cwd
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.path_edit.text.clone());
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            cx.emit(ContextPanelEvent::Toast("Copied".into()));
        }
        self.path_bar_menu = None;
        cx.notify();
    }

    fn path_bar_copy_host_path(&mut self, cx: &mut Context<Self>) {
        let container = self
            .cwd
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.path_edit.text.clone());
        if let Some(host) = self.docker_host_path_for(&container) {
            cx.write_to_clipboard(ClipboardItem::new_string(host));
            cx.emit(ContextPanelEvent::Toast("Copied host path".into()));
        }
        self.path_bar_menu = None;
        cx.notify();
    }

    /// Resolve a Docker Files path through bind mounts (Info inspect cache).
    fn docker_host_path_for(&self, container_path: &str) -> Option<String> {
        if self.files_kind != Some(FilesKind::Docker) {
            return None;
        }
        let snap = self.host_info.as_ref()?;
        if !snap.is_docker {
            return None;
        }
        // Prefer mounts from the same pane Files is bound to.
        if let (Some(bound), Some(info_pane)) = (self.bound_pane, self.host_info_pane) {
            if bound != info_pane {
                return None;
            }
        }
        docker::host_path_for_container_path(container_path, &snap.docker_volumes)
    }

    fn cancel_path_edit(&mut self, cx: &mut Context<Self>) {
        if let Some(cwd) = self.cwd.clone() {
            self.path_edit = RenameEdit::new(cwd);
        }
        self.editing_path = false;
        if self.prompt.is_none() {
            self._prompt_caret_blink = None;
        }
        cx.notify();
    }

    fn submit_path_edit(&mut self, cx: &mut Context<Self>) {
        // Trim paste/type noise so `" /path "` and Explorer-quoted paths resolve.
        let raw = self
            .path_edit
            .text
            .trim()
            .trim_matches('"')
            .trim()
            .to_string();
        self.path_edit.text = raw.clone();
        // `~` is a Unix path. Windows Explorer uses `%USERPROFILE%` instead.
        if self.files_kind == Some(FilesKind::Local) && cfg!(windows) {
            if local_fs::is_windows_env_path(&raw) {
                match local_fs::expand_windows_env(&raw) {
                    Ok(path) => self.navigate_typed_path(path, cx),
                    Err(msg) => {
                        self.error = Some(msg);
                        self.editing_path = true;
                        cx.notify();
                    }
                }
                return;
            }
            self.navigate_typed_path(raw, cx);
            return;
        }
        if local_fs::is_tilde_path(&raw) {
            self.submit_tilde_path(raw, cx);
            return;
        }
        self.navigate_typed_path(raw, cx);
    }

    fn begin_confirm_download_remote(&mut self, entry: RemoteEntry, cx: &mut Context<Self>) {
        self.editing_path = false;
        self.error = None;
        self.prompt = Some(FilesPrompt::ConfirmDownloadRemote { entry });
        self.start_prompt_caret_blink(cx);
        cx.notify();
    }

    fn apply_resolved_path(&mut self, resolved: ResolvedPath, cx: &mut Context<Self>) {
        match resolved {
            ResolvedPath::Dir(dir) => {
                self.editing_path = false;
                self.error = None;
                self.load_dir(dir, cx);
            }
            ResolvedPath::File(entry) => {
                if self.files_supports_transfer() {
                    self.begin_confirm_download_remote(entry, cx);
                } else {
                    // Local: open with the OS default app (same as double-click).
                    platform::open_path_detached(PathBuf::from(entry.path));
                    self.editing_path = false;
                    self.error = None;
                    cx.notify();
                }
            }
        }
    }

    /// Expand `~` / `~/…` then navigate. Home is cached after the first lookup.
    fn submit_tilde_path(&mut self, raw: String, cx: &mut Context<Self>) {
        match self.files_kind {
            Some(FilesKind::Local) => {
                let path = local_fs::expand_tilde(&raw, &default_local_home());
                self.navigate_typed_path(path, cx);
            }
            Some(FilesKind::Sftp) => {
                if let Some(home) = self.home.clone().filter(|h| !h.is_empty()) {
                    self.navigate_typed_path(local_fs::expand_tilde(&raw, &home), cx);
                    return;
                }
                let Some((_, sftp)) = self.focused_sftp(cx) else {
                    self.error = Some("No SSH session".into());
                    cx.notify();
                    return;
                };
                let (tx, rx) = flume::bounded(1);
                if sftp.request(SftpRequest::Home { reply: tx }).is_err() {
                    self.error = Some("SFTP unavailable".into());
                    cx.notify();
                    return;
                }
                self.listing = true;
                self.error = None;
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let result = rx.recv_async().await;
                    this.update(cx, |this, cx| {
                        this.listing = false;
                        match result {
                            Ok(Ok(home)) => {
                                this.home = Some(home.clone());
                                let path = local_fs::expand_tilde(&raw, &home);
                                this.navigate_typed_path(path, cx);
                            }
                            Ok(Err(err)) => {
                                this.error = Some(format!("{err:#}"));
                                this.editing_path = true;
                                cx.notify();
                            }
                            Err(_) => {
                                this.error = Some("SFTP home request cancelled".into());
                                this.editing_path = true;
                                cx.notify();
                            }
                        }
                    })
                    .ok();
                })
                .detach();
            }
            Some(FilesKind::Docker) => {
                if let Some(home) = self.home.clone().filter(|h| !h.is_empty()) {
                    self.navigate_typed_path(local_fs::expand_tilde(&raw, &home), cx);
                    return;
                }
                let Some((_, container, sftp)) = self.focused_docker(cx) else {
                    self.error = Some("Docker container unavailable".into());
                    cx.notify();
                    return;
                };
                if let Some(sftp) = sftp {
                    let (tx, rx) = flume::bounded(1);
                    if sftp
                        .request(SftpRequest::DockerHome {
                            container,
                            reply: tx,
                        })
                        .is_err()
                    {
                        self.error = Some("SSH session unavailable".into());
                        cx.notify();
                        return;
                    }
                    self.listing = true;
                    self.error = None;
                    cx.notify();
                    cx.spawn(async move |this, cx| {
                        let result = rx.recv_async().await;
                        this.update(cx, |this, cx| {
                            this.listing = false;
                            match result {
                                Ok(Ok(home)) => {
                                    this.home = Some(home.clone());
                                    let path = local_fs::expand_tilde(&raw, &home);
                                    this.navigate_typed_path(path, cx);
                                }
                                Ok(Err(err)) => {
                                    this.error = Some(format!("{err:#}"));
                                    this.editing_path = true;
                                    cx.notify();
                                }
                                Err(_) => {
                                    this.error = Some("Docker home request cancelled".into());
                                    this.editing_path = true;
                                    cx.notify();
                                }
                            }
                        })
                        .ok();
                    })
                    .detach();
                    return;
                }
                self.listing = true;
                self.error = None;
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn(async move { docker_fs::home_dir(&container) })
                        .await;
                    this.update(cx, |this, cx| {
                        this.listing = false;
                        match result {
                            Ok(home) => {
                                this.home = Some(home.clone());
                                let path = local_fs::expand_tilde(&raw, &home);
                                this.navigate_typed_path(path, cx);
                            }
                            Err(err) => {
                                this.error = Some(format!("{err:#}"));
                                this.editing_path = true;
                                cx.notify();
                            }
                        }
                    })
                    .ok();
                })
                .detach();
            }
            None => {
                self.error = Some("No session open".into());
                cx.notify();
            }
        }
    }

    fn navigate_typed_path(&mut self, raw: String, cx: &mut Context<Self>) {
        match self.files_kind {
            Some(FilesKind::Local) => match local_fs::resolve_existing_path(&raw) {
                Ok(resolved) => self.apply_resolved_path(resolved, cx),
                Err(msg) => {
                    self.error = Some(msg);
                    self.editing_path = true;
                    cx.notify();
                }
            },
            Some(FilesKind::Docker) => {
                let Some((_, container, sftp)) = self.focused_docker(cx) else {
                    self.error = Some("Docker container unavailable".into());
                    cx.notify();
                    return;
                };
                let trimmed = raw.trim().trim_matches('"').trim().to_string();
                if trimmed.is_empty() {
                    self.error = Some("Path is empty".into());
                    cx.notify();
                    return;
                }
                if let Some(sftp) = sftp {
                    let (tx, rx) = flume::bounded(1);
                    if sftp
                        .request(SftpRequest::DockerResolvePath {
                            container,
                            path: trimmed,
                            reply: tx,
                        })
                        .is_err()
                    {
                        self.error = Some("SSH session unavailable".into());
                        cx.notify();
                        return;
                    }
                    self.listing = true;
                    cx.notify();
                    cx.spawn(async move |this, cx| {
                        let result = rx.recv_async().await;
                        this.update(cx, |this, cx| {
                            this.listing = false;
                            match result {
                                Ok(Ok(resolved)) => this.apply_resolved_path(resolved, cx),
                                Ok(Err(msg)) => {
                                    this.error = Some(msg);
                                    this.editing_path = true;
                                    cx.notify();
                                }
                                Err(_) => {
                                    this.error = Some("Path check cancelled".into());
                                    this.editing_path = true;
                                    cx.notify();
                                }
                            }
                        })
                        .ok();
                    })
                    .detach();
                    return;
                }
                self.listing = true;
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn(async move {
                            docker_fs::resolve_existing_path(&container, &trimmed)
                        })
                        .await;
                    this.update(cx, |this, cx| {
                        this.listing = false;
                        match result {
                            Ok(resolved) => this.apply_resolved_path(resolved, cx),
                            Err(msg) => {
                                this.error = Some(msg);
                                this.editing_path = true;
                                cx.notify();
                            }
                        }
                    })
                    .ok();
                })
                .detach();
            }
            Some(FilesKind::Sftp) => {
                let trimmed = raw.trim().trim_matches('"').trim().to_string();
                if trimmed.is_empty() {
                    self.error = Some("Path is empty".into());
                    cx.notify();
                    return;
                }
                let Some((_, sftp)) = self.focused_sftp(cx) else {
                    self.error = Some("No SSH session".into());
                    cx.notify();
                    return;
                };
                let (tx, rx) = flume::bounded(1);
                if sftp
                    .request(SftpRequest::ResolvePath {
                        path: trimmed.clone(),
                        reply: tx,
                    })
                    .is_err()
                {
                    self.error = Some("SFTP unavailable".into());
                    cx.notify();
                    return;
                }
                self.listing = true;
                self.browse_sudo_path = None;
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let result = rx.recv_async().await;
                    this.update(cx, |this, cx| {
                        this.listing = false;
                        match result {
                            Ok(Ok(resolved)) => this.apply_resolved_path(resolved, cx),
                            Ok(Err(msg)) => {
                                this.note_browse_permission_denied(&trimmed, &msg);
                                cx.notify();
                            }
                            Err(_) => {
                                this.error = Some("Path check cancelled".into());
                                this.editing_path = true;
                                this.browse_sudo_path = None;
                                cx.notify();
                            }
                        }
                    })
                    .ok();
                })
                .detach();
            }
            None => {
                self.error = Some("No session open".into());
                cx.notify();
            }
        }
    }

    fn handle_path_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        if !self.editing_path || self.prompt.is_some() {
            return false;
        }

        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        let chord = mods.control || mods.platform;

        if key == "enter" {
            self.submit_path_edit(cx);
            return true;
        }
        if key == "escape" {
            self.cancel_path_edit(cx);
            return true;
        }

        let edit = &mut self.path_edit;

        if chord && key.eq_ignore_ascii_case("a") {
            edit.select_all();
            cx.notify();
            return true;
        }
        if chord && key.eq_ignore_ascii_case("c") {
            let text = if edit.has_selection() {
                edit.selected_text()
            } else {
                edit.text.clone()
            };
            if !text.is_empty() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            return true;
        }
        if chord && key.eq_ignore_ascii_case("x") {
            let text = if edit.has_selection() {
                edit.selected_text()
            } else {
                edit.text.clone()
            };
            if !text.is_empty() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            if edit.has_selection() {
                edit.delete_selection();
            } else {
                edit.text.clear();
                edit.cursor = 0;
                edit.anchor = 0;
            }
            cx.notify();
            return true;
        }
        if (chord && key.eq_ignore_ascii_case("v"))
            || (mods.shift && key.eq_ignore_ascii_case("insert"))
        {
            if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
                let cleaned = text.replace('\r', "").replace('\n', "");
                if !cleaned.is_empty() {
                    edit.insert(&cleaned);
                    cx.notify();
                }
            }
            return true;
        }
        if key == "backspace" {
            edit.backspace();
            cx.notify();
            return true;
        }
        if key == "delete" {
            edit.delete_forward();
            cx.notify();
            return true;
        }
        if key == "left" {
            edit.move_left(mods.shift);
            cx.notify();
            return true;
        }
        if key == "right" {
            edit.move_right(mods.shift);
            cx.notify();
            return true;
        }
        if key == "home" {
            edit.move_home(mods.shift);
            cx.notify();
            return true;
        }
        if key == "end" {
            edit.move_end(mods.shift);
            cx.notify();
            return true;
        }
        if let Some(cleaned) = typed_text_from_keystroke(&event.keystroke) {
            if !chord {
                edit.insert(&cleaned);
                cx.notify();
                return true;
            }
        }
        false
    }

    fn begin_search_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cwd.is_none() {
            return;
        }
        if self.editing_path {
            self.cancel_path_edit(cx);
        }
        self.search_open = true;
        self.editing_search = true;
        self.search_selecting = false;
        self.entry_menu = None;
        self.transfer_menu = None;
        self.search_edit.move_end(false);
        self.search_edit.caret_visible = true;
        self.start_prompt_caret_blink(cx);
        self.focus_handle.focus(window);
        cx.notify();
    }

    fn begin_search_mouse_select(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.cwd.is_none() {
            return;
        }
        if self.editing_path {
            self.cancel_path_edit(cx);
        }
        self.search_open = true;
        self.editing_search = true;
        self.entry_menu = None;
        self.transfer_menu = None;
        self.focus_handle.focus(window);
        let extend = event.modifiers.shift;
        if event.click_count >= 2 {
            self.search_edit.select_all();
            self.search_selecting = false;
        } else {
            let idx = self.search_index_at_pointer(event.position);
            self.search_edit.set_caret(idx, extend);
            self.search_selecting = true;
        }
        self.search_edit.caret_visible = true;
        self.start_prompt_caret_blink(cx);
        cx.notify();
    }

    fn update_search_mouse_select(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if !self.search_selecting || !self.editing_search {
            return;
        }
        let idx = self.search_index_at_pointer(position);
        self.search_edit.set_caret(idx, true);
        self.search_edit.caret_visible = true;
        cx.notify();
    }

    fn end_search_mouse_select(&mut self, cx: &mut Context<Self>) {
        if self.search_selecting {
            self.search_selecting = false;
            cx.notify();
        }
    }

    fn search_index_at_pointer(&self, position: Point<Pixels>) -> usize {
        let Some(bounds) = self.search_edit_bounds else {
            return self.search_edit.char_len();
        };
        let local_x: f32 = (position.x - bounds.origin.x).into();
        self.search_edit.char_index_at_x(local_x, FILTER_CHAR_W)
    }

    fn toggle_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cwd.is_none() {
            return;
        }
        if self.search_open {
            self.close_search(cx);
        } else {
            self.begin_search_edit(window, cx);
        }
    }

    fn close_search(&mut self, cx: &mut Context<Self>) {
        self.search_edit = filter_edit("");
        self.editing_search = false;
        self.search_open = false;
        self.search_selecting = false;
        if self.prompt.is_none() && !self.editing_path {
            self._prompt_caret_blink = None;
        }
        cx.notify();
    }

    fn clear_search_text(&mut self, cx: &mut Context<Self>) {
        self.search_edit = filter_edit("");
        self.editing_search = true;
        self.search_selecting = false;
        self.search_edit.caret_visible = true;
        self.start_prompt_caret_blink(cx);
        cx.notify();
    }

    fn handle_search_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        let chord = mods.control || mods.platform;

        // Ctrl/Cmd+F opens / focuses the filter.
        if chord && key.eq_ignore_ascii_case("f") {
            if self.prompt.is_some() || self.cwd.is_none() {
                return false;
            }
            if self.editing_path {
                if let Some(cwd) = self.cwd.clone() {
                    self.path_edit = RenameEdit::new(cwd);
                }
                self.editing_path = false;
            }
            self.search_open = true;
            self.editing_search = true;
            self.search_edit.select_all();
            self.start_prompt_caret_blink(cx);
            cx.notify();
            return true;
        }

        if !self.search_open || self.prompt.is_some() || self.editing_path {
            return false;
        }
        if !self.editing_search {
            // Bar visible but not focused: Esc closes it.
            if key == "escape" {
                self.close_search(cx);
                return true;
            }
            return false;
        }

        if key == "escape" {
            if !self.search_edit.text.is_empty() {
                self.clear_search_text(cx);
            } else {
                self.close_search(cx);
            }
            return true;
        }
        if key == "enter" {
            self.editing_search = false;
            if self.prompt.is_none() {
                self._prompt_caret_blink = None;
            }
            cx.notify();
            return true;
        }

        let edit = &mut self.search_edit;

        if chord && key.eq_ignore_ascii_case("a") {
            edit.select_all();
            cx.notify();
            return true;
        }
        if chord && key.eq_ignore_ascii_case("c") {
            let text = if edit.has_selection() {
                edit.selected_text()
            } else {
                edit.text.clone()
            };
            if !text.is_empty() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            return true;
        }
        if chord && key.eq_ignore_ascii_case("x") {
            let text = if edit.has_selection() {
                edit.selected_text()
            } else {
                edit.text.clone()
            };
            if !text.is_empty() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            if edit.has_selection() {
                edit.delete_selection();
            } else {
                edit.text.clear();
                edit.cursor = 0;
                edit.anchor = 0;
            }
            cx.notify();
            return true;
        }
        if (chord && key.eq_ignore_ascii_case("v"))
            || (mods.shift && key.eq_ignore_ascii_case("insert"))
        {
            if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
                let cleaned = text.replace('\r', "").replace('\n', "");
                if !cleaned.is_empty() {
                    edit.insert(&cleaned);
                    cx.notify();
                }
            }
            return true;
        }
        if key == "backspace" {
            edit.backspace();
            cx.notify();
            return true;
        }
        if key == "delete" {
            edit.delete_forward();
            cx.notify();
            return true;
        }
        if key == "left" {
            edit.move_left(mods.shift);
            cx.notify();
            return true;
        }
        if key == "right" {
            edit.move_right(mods.shift);
            cx.notify();
            return true;
        }
        if key == "home" {
            edit.move_home(mods.shift);
            cx.notify();
            return true;
        }
        if key == "end" {
            edit.move_end(mods.shift);
            cx.notify();
            return true;
        }
        if let Some(cleaned) = typed_text_from_keystroke(&event.keystroke) {
            if !chord {
                edit.insert(&cleaned);
                cx.notify();
                return true;
            }
        }
        false
    }

    fn filtered_entries(&self) -> Vec<RemoteEntry> {
        let q = self.search_edit.text.trim();
        let mut entries: Vec<RemoteEntry> = if q.is_empty() {
            self.entries.clone()
        } else {
            self.entries
                .iter()
                .filter(|e| name_matches(&e.name, q))
                .cloned()
                .collect()
        };
        let field = self.sort_field;
        let asc = self.sort_asc;
        entries.sort_by(|a, b| cmp_entries(a, b, field, asc));
        entries
    }

    fn toggle_sort(&mut self, field: SortField, cx: &mut Context<Self>) {
        if self.sort_field == field {
            self.sort_asc = !self.sort_asc;
        } else {
            self.sort_field = field;
            self.sort_asc = true;
        }
        cx.notify();
    }

    fn cancel_prompt(&mut self, cx: &mut Context<Self>) {
        self.prompt = None;
        self._prompt_caret_blink = None;
        cx.notify();
    }

    fn submit_prompt(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.prompt.take() else {
            return;
        };
        self._prompt_caret_blink = None;
        match prompt {
            FilesPrompt::NewFolder { edit } => {
                let name = edit.text.trim().to_string();
                if name.is_empty() || name.contains('/') || name.contains('\\') {
                    self.error = Some("Invalid folder name".into());
                    self.prompt = Some(FilesPrompt::NewFolder { edit });
                    self.start_prompt_caret_blink(cx);
                    cx.notify();
                    return;
                }
                let Some(cwd) = self.cwd.clone() else {
                    return;
                };
                let path = match self.files_kind {
                    Some(FilesKind::Sftp | FilesKind::Docker) => join_remote(&cwd, &name),
                    Some(FilesKind::Local) => local_fs::join_child(&cwd, &name)
                        .to_string_lossy()
                        .into_owned(),
                    None => return,
                };
                self.run_mkdir(path, cx);
            }
            FilesPrompt::Rename { path, is_dir, edit } => {
                let name = edit.text.trim().to_string();
                if name.is_empty() || name.contains('/') || name.contains('\\') {
                    self.error = Some("Invalid name".into());
                    self.prompt = Some(FilesPrompt::Rename {
                        path,
                        is_dir,
                        edit: RenameEdit::new(name),
                    });
                    self.start_prompt_caret_blink(cx);
                    cx.notify();
                    return;
                }
                let parent = match self.files_kind {
                    Some(FilesKind::Local) => local_fs::parent_path(&path),
                    Some(FilesKind::Docker) => docker_fs::parent_path(&path),
                    _ => parent_remote(&path),
                };
                let Some(parent) = parent.or_else(|| self.cwd.clone()) else {
                    return;
                };
                let to = match self.files_kind {
                    Some(FilesKind::Sftp | FilesKind::Docker) => join_remote(&parent, &name),
                    Some(FilesKind::Local) => local_fs::join_child(&parent, &name)
                        .to_string_lossy()
                        .into_owned(),
                    None => return,
                };
                self.run_rename(path, to, cx);
            }
            FilesPrompt::Chmod { path, edit } => match local_fs::parse_mode(&edit.text) {
                Ok(mode) => self.run_chmod(path, mode, cx),
                Err(err) => {
                    self.error = Some(format!("{err:#}"));
                    self.prompt = Some(FilesPrompt::Chmod { path, edit });
                    self.start_prompt_caret_blink(cx);
                    cx.notify();
                }
            },
            FilesPrompt::ConfirmDelete {
                path,
                is_dir,
                name: _,
            } => {
                self.run_remove(path, is_dir, cx);
            }
            FilesPrompt::ConfirmDownloadRemote { entry } => {
                let dest = self
                    .last_download_dir
                    .clone()
                    .unwrap_or_else(default_download_dir);
                self.download_entry(
                    entry,
                    false,
                    TransferOptions::default(),
                    Some(PathBuf::from(dest)),
                    cx,
                );
            }
            FilesPrompt::TransferSettings(form) => {
                self.submit_transfer_settings(form, cx);
            }
            FilesPrompt::SudoPassword {
                target,
                edit,
                use_session_password,
                has_session_password,
                user,
                error: _,
            } => {
                let typed = edit.text.clone(); // keep spaces; only trim ends
                let typed = typed.trim_end_matches(['\r', '\n']).to_string();
                let (session_pw, _) = self.focused_session_passwords(cx);
                let mode = if !typed.is_empty() {
                    crate::session::sudo_transfer::SudoMode::Password(typed)
                } else if use_session_password {
                    match session_pw.filter(|p| !p.is_empty()) {
                        Some(pw) => crate::session::sudo_transfer::SudoMode::Password(pw),
                        None => {
                            self.prompt = Some(FilesPrompt::SudoPassword {
                                target,
                                edit,
                                use_session_password,
                                has_session_password,
                                user,
                                error: Some("No SSH session password to try".into()),
                            });
                            self.start_prompt_caret_blink(cx);
                            cx.notify();
                            return;
                        }
                    }
                } else {
                    crate::session::sudo_transfer::SudoMode::Passwordless
                };
                match target {
                    SudoPromptTarget::Transfer(id) => self.spawn_elevated_retry(id, mode, cx),
                    SudoPromptTarget::Browse(path) => {
                        self.spawn_browse_with_sudo(path, mode, cx)
                    }
                }
            }
        }
    }

    fn submit_transfer_settings(
        &mut self,
        form: TransferSettingsForm,
        cx: &mut Context<Self>,
    ) {
        let dest = form.dest.text.trim().to_string();
        if dest.is_empty() {
            self.error = Some("Destination path is required".into());
            self.prompt = Some(FilesPrompt::TransferSettings(form));
            self.start_prompt_caret_blink(cx);
            cx.notify();
            return;
        }
        let options = form.build_options();

        match form.pending {
            PendingTransfer::Download { entry } => {
                let dest_path = PathBuf::from(&dest);
                self.last_download_dir = Some(dest.clone());
                self.download_entry(entry, false, options, Some(dest_path), cx);
            }
            PendingTransfer::Upload { pane_id, locals } => {
                match self.files_kind {
                    Some(FilesKind::Docker) => {
                        let Some((_, container, sftp)) = self.focused_docker(cx) else {
                            self.error = Some("Docker container unavailable".into());
                            cx.notify();
                            return;
                        };
                        let target = if sftp.is_some() {
                            // Docker-over-SSH: must dial over SSH, never local docker.
                            match self.focused_transfer_target(cx) {
                                Some(t) => Some(t),
                                None => {
                                    self.error = Some("SSH session unavailable".into());
                                    cx.notify();
                                    return;
                                }
                            }
                        } else {
                            None
                        };
                        self.start_uploads_docker(pane_id, container, target, dest, locals, cx);
                    }
                    _ => {
                        let Some((_, target)) = self.focused_transfer(cx) else {
                            self.error = Some("No SSH session".into());
                            cx.notify();
                            return;
                        };
                        self.start_uploads(pane_id, target, dest, locals, options, cx);
                    }
                }
            }
        }
    }

    fn run_mkdir(&mut self, path: String, cx: &mut Context<Self>) {
        match self.files_kind {
            Some(FilesKind::Sftp) => {
                let Some((_, sftp)) = self.focused_sftp(cx) else {
                    return;
                };
                let (tx, rx) = flume::bounded(1);
                if sftp
                    .request(SftpRequest::Mkdir {
                        path: path.clone(),
                        reply: tx,
                    })
                    .is_err()
                {
                    self.error = Some("SFTP unavailable".into());
                    cx.notify();
                    return;
                }
                cx.spawn(async move |this, cx| {
                    let result = rx.recv_async().await;
                    this.update(cx, |this, cx| {
                        match result {
                            Ok(Ok(())) => {
                                if let Some(cwd) = this.cwd.clone() {
                                    this.load_dir(cwd, cx);
                                }
                            }
                            Ok(Err(err)) => this.error = Some(format!("{err:#}")),
                            Err(_) => this.error = Some("Mkdir cancelled".into()),
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            Some(FilesKind::Local) => {
                let path_buf = PathBuf::from(&path);
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn(async move { local_fs::create_dir(&path_buf) })
                        .await;
                    this.update(cx, |this, cx| {
                        match result {
                            Ok(()) => {
                                if let Some(cwd) = this.cwd.clone() {
                                    this.load_dir(cwd, cx);
                                }
                            }
                            Err(err) => this.error = Some(format!("{err:#}")),
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            Some(FilesKind::Docker) => {
                let Some((_, container, sftp)) = self.focused_docker(cx) else {
                    return;
                };
                if let Some(sftp) = sftp {
                    let (tx, rx) = flume::bounded(1);
                    if sftp
                        .request(SftpRequest::DockerMkdir {
                            container,
                            path: path.clone(),
                            reply: tx,
                        })
                        .is_err()
                    {
                        self.error = Some("SSH session unavailable".into());
                        cx.notify();
                        return;
                    }
                    cx.spawn(async move |this, cx| {
                        let result = rx.recv_async().await;
                        this.update(cx, |this, cx| {
                            match result {
                                Ok(Ok(())) => {
                                    if let Some(cwd) = this.cwd.clone() {
                                        this.load_dir(cwd, cx);
                                    }
                                }
                                Ok(Err(err)) => this.error = Some(format!("{err:#}")),
                                Err(_) => this.error = Some("Mkdir cancelled".into()),
                            }
                            cx.notify();
                        })
                        .ok();
                    })
                    .detach();
                    return;
                }
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn(async move {
                            docker_fs::create_dir(&container, &path)
                        })
                        .await;
                    this.update(cx, |this, cx| {
                        match result {
                            Ok(()) => {
                                if let Some(cwd) = this.cwd.clone() {
                                    this.load_dir(cwd, cx);
                                }
                            }
                            Err(err) => this.error = Some(format!("{err:#}")),
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            None => {}
        }
    }

    fn run_rename(&mut self, from: String, to: String, cx: &mut Context<Self>) {
        match self.files_kind {
            Some(FilesKind::Sftp) => {
                let Some((_, sftp)) = self.focused_sftp(cx) else {
                    return;
                };
                let (tx, rx) = flume::bounded(1);
                if sftp
                    .request(SftpRequest::Rename {
                        from: from.clone(),
                        to: to.clone(),
                        reply: tx,
                    })
                    .is_err()
                {
                    self.error = Some("SFTP unavailable".into());
                    cx.notify();
                    return;
                }
                cx.spawn(async move |this, cx| {
                    let result = rx.recv_async().await;
                    this.update(cx, |this, cx| {
                        match result {
                            Ok(Ok(())) => {
                                if let Some(cwd) = this.cwd.clone() {
                                    this.load_dir(cwd, cx);
                                }
                            }
                            Ok(Err(err)) => this.error = Some(format!("{err:#}")),
                            Err(_) => this.error = Some("Rename cancelled".into()),
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            Some(FilesKind::Local) => {
                let from_p = PathBuf::from(&from);
                let to_p = PathBuf::from(&to);
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn(async move { local_fs::rename(&from_p, &to_p) })
                        .await;
                    this.update(cx, |this, cx| {
                        match result {
                            Ok(()) => {
                                if let Some(cwd) = this.cwd.clone() {
                                    this.load_dir(cwd, cx);
                                }
                            }
                            Err(err) => this.error = Some(format!("{err:#}")),
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            Some(FilesKind::Docker) => {
                let Some((_, container, sftp)) = self.focused_docker(cx) else {
                    return;
                };
                if let Some(sftp) = sftp {
                    let (tx, rx) = flume::bounded(1);
                    if sftp
                        .request(SftpRequest::DockerRename {
                            container,
                            from: from.clone(),
                            to: to.clone(),
                            reply: tx,
                        })
                        .is_err()
                    {
                        self.error = Some("SSH session unavailable".into());
                        cx.notify();
                        return;
                    }
                    cx.spawn(async move |this, cx| {
                        let result = rx.recv_async().await;
                        this.update(cx, |this, cx| {
                            match result {
                                Ok(Ok(())) => {
                                    if let Some(cwd) = this.cwd.clone() {
                                        this.load_dir(cwd, cx);
                                    }
                                }
                                Ok(Err(err)) => this.error = Some(format!("{err:#}")),
                                Err(_) => this.error = Some("Rename cancelled".into()),
                            }
                            cx.notify();
                        })
                        .ok();
                    })
                    .detach();
                    return;
                }
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn(async move {
                            docker_fs::rename(&container, &from, &to)
                        })
                        .await;
                    this.update(cx, |this, cx| {
                        match result {
                            Ok(()) => {
                                if let Some(cwd) = this.cwd.clone() {
                                    this.load_dir(cwd, cx);
                                }
                            }
                            Err(err) => this.error = Some(format!("{err:#}")),
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            None => {}
        }
    }

    fn run_chmod(&mut self, path: String, mode: u32, cx: &mut Context<Self>) {
        match self.files_kind {
            Some(FilesKind::Sftp) => {
                let Some((_, sftp)) = self.focused_sftp(cx) else {
                    return;
                };
                let (tx, rx) = flume::bounded(1);
                if sftp
                    .request(SftpRequest::Chmod {
                        path: path.clone(),
                        mode,
                        reply: tx,
                    })
                    .is_err()
                {
                    self.error = Some("SFTP unavailable".into());
                    cx.notify();
                    return;
                }
                cx.spawn(async move |this, cx| {
                    let result = rx.recv_async().await;
                    this.update(cx, |this, cx| {
                        match result {
                            Ok(Ok(())) => {
                                if let Some(cwd) = this.cwd.clone() {
                                    this.load_dir(cwd, cx);
                                }
                            }
                            Ok(Err(err)) => this.error = Some(format!("{err:#}")),
                            Err(_) => this.error = Some("Chmod cancelled".into()),
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            Some(FilesKind::Local) => {
                let path_buf = PathBuf::from(&path);
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn(async move { local_fs::chmod(&path_buf, mode) })
                        .await;
                    this.update(cx, |this, cx| {
                        match result {
                            Ok(()) => {
                                if let Some(cwd) = this.cwd.clone() {
                                    this.load_dir(cwd, cx);
                                }
                            }
                            Err(err) => this.error = Some(format!("{err:#}")),
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            Some(FilesKind::Docker) => {
                let Some((_, container, sftp)) = self.focused_docker(cx) else {
                    return;
                };
                if let Some(sftp) = sftp {
                    let (tx, rx) = flume::bounded(1);
                    if sftp
                        .request(SftpRequest::DockerChmod {
                            container,
                            path: path.clone(),
                            mode,
                            reply: tx,
                        })
                        .is_err()
                    {
                        self.error = Some("SSH session unavailable".into());
                        cx.notify();
                        return;
                    }
                    cx.spawn(async move |this, cx| {
                        let result = rx.recv_async().await;
                        this.update(cx, |this, cx| {
                            match result {
                                Ok(Ok(())) => {
                                    if let Some(cwd) = this.cwd.clone() {
                                        this.load_dir(cwd, cx);
                                    }
                                }
                                Ok(Err(err)) => this.error = Some(format!("{err:#}")),
                                Err(_) => this.error = Some("Chmod cancelled".into()),
                            }
                            cx.notify();
                        })
                        .ok();
                    })
                    .detach();
                    return;
                }
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn(async move {
                            docker_fs::chmod(&container, &path, mode)
                        })
                        .await;
                    this.update(cx, |this, cx| {
                        match result {
                            Ok(()) => {
                                if let Some(cwd) = this.cwd.clone() {
                                    this.load_dir(cwd, cx);
                                }
                            }
                            Err(err) => this.error = Some(format!("{err:#}")),
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            None => {}
        }
    }

    fn run_remove(&mut self, path: String, is_dir: bool, cx: &mut Context<Self>) {
        match self.files_kind {
            Some(FilesKind::Sftp) => {
                let Some((_, sftp)) = self.focused_sftp(cx) else {
                    return;
                };
                let (tx, rx) = flume::bounded(1);
                if sftp
                    .request(SftpRequest::Remove {
                        path: path.clone(),
                        is_dir,
                        reply: tx,
                    })
                    .is_err()
                {
                    self.error = Some("SFTP unavailable".into());
                    cx.notify();
                    return;
                }
                cx.spawn(async move |this, cx| {
                    let result = rx.recv_async().await;
                    this.update(cx, |this, cx| {
                        match result {
                            Ok(Ok(())) => {
                                if let Some(cwd) = this.cwd.clone() {
                                    this.load_dir(cwd, cx);
                                }
                            }
                            Ok(Err(err)) => this.error = Some(format!("{err:#}")),
                            Err(_) => this.error = Some("Delete cancelled".into()),
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            Some(FilesKind::Local) => {
                let path_buf = PathBuf::from(&path);
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn(async move { local_fs::remove_path(&path_buf, is_dir) })
                        .await;
                    this.update(cx, |this, cx| {
                        match result {
                            Ok(()) => {
                                if let Some(cwd) = this.cwd.clone() {
                                    this.load_dir(cwd, cx);
                                }
                            }
                            Err(err) => this.error = Some(format!("{err:#}")),
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            Some(FilesKind::Docker) => {
                let Some((_, container, sftp)) = self.focused_docker(cx) else {
                    return;
                };
                if let Some(sftp) = sftp {
                    let (tx, rx) = flume::bounded(1);
                    if sftp
                        .request(SftpRequest::DockerRemove {
                            container,
                            path: path.clone(),
                            is_dir,
                            reply: tx,
                        })
                        .is_err()
                    {
                        self.error = Some("SSH session unavailable".into());
                        cx.notify();
                        return;
                    }
                    cx.spawn(async move |this, cx| {
                        let result = rx.recv_async().await;
                        this.update(cx, |this, cx| {
                            match result {
                                Ok(Ok(())) => {
                                    if let Some(cwd) = this.cwd.clone() {
                                        this.load_dir(cwd, cx);
                                    }
                                }
                                Ok(Err(err)) => this.error = Some(format!("{err:#}")),
                                Err(_) => this.error = Some("Delete cancelled".into()),
                            }
                            cx.notify();
                        })
                        .ok();
                    })
                    .detach();
                    return;
                }
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn(async move {
                            docker_fs::remove_path(&container, &path, is_dir)
                        })
                        .await;
                    this.update(cx, |this, cx| {
                        match result {
                            Ok(()) => {
                                if let Some(cwd) = this.cwd.clone() {
                                    this.load_dir(cwd, cx);
                                }
                            }
                            Err(err) => this.error = Some(format!("{err:#}")),
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            None => {}
        }
    }

    fn prompt_title(prompt: &FilesPrompt) -> &'static str {
        match prompt {
            FilesPrompt::NewFolder { .. } => "New folder",
            FilesPrompt::Rename { .. } => "Rename",
            FilesPrompt::Chmod { .. } => "Permissions (octal)",
            FilesPrompt::ConfirmDelete { .. } => "Delete?",
            FilesPrompt::ConfirmDownloadRemote { .. } => "Download file?",
            FilesPrompt::TransferSettings(form) => form.title(),
            FilesPrompt::SudoPassword { .. } => "Sudo password",
        }
    }

    fn prompt_edit_mut(&mut self) -> Option<&mut RenameEdit> {
        match self.prompt.as_mut()? {
            FilesPrompt::NewFolder { edit }
            | FilesPrompt::Rename { edit, .. }
            | FilesPrompt::Chmod { edit, .. }
            | FilesPrompt::SudoPassword { edit, .. } => Some(edit),
            FilesPrompt::TransferSettings(form) => Some(form.focused_edit_mut()),
            FilesPrompt::ConfirmDelete { .. }
            | FilesPrompt::ConfirmDownloadRemote { .. } => None,
        }
    }

    fn handle_temp_forward_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        if self.forward_temp.is_none() {
            return false;
        }
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        let chord = mods.control || mods.platform;
        let shift = mods.shift;

        if key == "escape" {
            self.forward_temp = None;
            cx.notify();
            return true;
        }
        if key == "enter" {
            self.submit_temporary_forward(cx);
            return true;
        }
        if key == "tab" {
            if let Some(edit) = self.forward_temp.as_mut() {
                edit.focus = match (edit.focus, shift) {
                    (TempForwardField::BindPort, false) => TempForwardField::TargetHost,
                    (TempForwardField::TargetHost, false) => TempForwardField::TargetPort,
                    (TempForwardField::TargetPort, false) => TempForwardField::Name,
                    (TempForwardField::Name, false) => TempForwardField::BindPort,
                    (TempForwardField::BindPort, true) => TempForwardField::Name,
                    (TempForwardField::Name, true) => TempForwardField::TargetPort,
                    (TempForwardField::TargetPort, true) => TempForwardField::TargetHost,
                    (TempForwardField::TargetHost, true) => TempForwardField::BindPort,
                };
            }
            cx.notify();
            return true;
        }

        let Some(edit) = self.forward_temp.as_mut() else {
            return false;
        };
        let field = match edit.focus {
            TempForwardField::BindPort => &mut edit.bind_port,
            TempForwardField::TargetHost => &mut edit.target_host,
            TempForwardField::TargetPort => &mut edit.target_port,
            TempForwardField::Name => &mut edit.name,
        };
        if chord && key.eq_ignore_ascii_case("a") {
            field.select_all();
            cx.notify();
            return true;
        }
        if key == "backspace" {
            field.backspace();
            cx.notify();
            return true;
        }
        if key == "delete" {
            field.delete_forward();
            cx.notify();
            return true;
        }
        if let Some(cleaned) = typed_text_from_keystroke(&event.keystroke) {
            if !chord {
                field.insert(&cleaned);
                cx.notify();
                return true;
            }
        }
        false
    }

    /// Switch to Info and scroll attention to port forwards (status bar click).
    pub fn focus_port_forwards(&mut self, cx: &mut Context<Self>) {
        self.active_tab = PanelTab::Info;
        self.ensure_host_info(cx);
        cx.notify();
    }

    fn handle_prompt_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        if self.handle_temp_forward_key(event, cx) {
            return true;
        }
        if self.prompt.is_none() {
            return false;
        }
        if matches!(
            self.prompt,
            Some(
                FilesPrompt::ConfirmDelete { .. }
                    | FilesPrompt::ConfirmDownloadRemote { .. }
            )
        ) {
            let key = event.keystroke.key.as_str();
            if key == "escape" {
                self.cancel_prompt(cx);
                return true;
            }
            if key == "enter" {
                self.submit_prompt(cx);
                return true;
            }
            return false;
        }

        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        let shift = mods.shift;
        let chord = mods.control || mods.platform;

        if key == "tab"
            && matches!(self.prompt, Some(FilesPrompt::TransferSettings(_)))
        {
            if let Some(FilesPrompt::TransferSettings(form)) = self.prompt.as_mut() {
                form.cycle_focus(shift);
            }
            cx.notify();
            return true;
        }

        if key == "enter" {
            self.submit_prompt(cx);
            return true;
        }
        if key == "escape" {
            self.cancel_prompt(cx);
            return true;
        }

        let Some(edit) = self.prompt_edit_mut() else {
            return false;
        };

        if chord && key.eq_ignore_ascii_case("a") {
            edit.select_all();
            cx.notify();
            return true;
        }
        if chord && key.eq_ignore_ascii_case("c") {
            let text = if edit.has_selection() {
                edit.selected_text()
            } else {
                edit.text.clone()
            };
            if !text.is_empty() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            return true;
        }
        if chord && key.eq_ignore_ascii_case("x") {
            let text = if edit.has_selection() {
                edit.selected_text()
            } else {
                edit.text.clone()
            };
            if !text.is_empty() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            if edit.has_selection() {
                edit.delete_selection();
            } else {
                edit.text.clear();
                edit.cursor = 0;
                edit.anchor = 0;
            }
            cx.notify();
            return true;
        }
        if (chord && key.eq_ignore_ascii_case("v"))
            || (mods.shift && key.eq_ignore_ascii_case("insert"))
        {
            if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
                let cleaned = text.replace('\r', "").replace('\n', "");
                if !cleaned.is_empty() {
                    edit.insert(&cleaned);
                    cx.notify();
                }
            }
            return true;
        }
        if key == "backspace" {
            edit.backspace();
            cx.notify();
            return true;
        }
        if key == "delete" {
            edit.delete_forward();
            cx.notify();
            return true;
        }
        if key == "left" {
            edit.move_left(shift);
            cx.notify();
            return true;
        }
        if key == "right" {
            edit.move_right(shift);
            cx.notify();
            return true;
        }
        if key == "home" {
            edit.move_home(shift);
            cx.notify();
            return true;
        }
        if key == "end" {
            edit.move_end(shift);
            cx.notify();
            return true;
        }
        if let Some(cleaned) = typed_text_from_keystroke(&event.keystroke) {
            if !chord {
                edit.insert(&cleaned);
                cx.notify();
                return true;
            }
        }
        false
    }

    fn tab_btn(
        &self,
        id: &'static str,
        label: &'static str,
        tab: PanelTab,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = self.active_tab == tab;
        div()
            .id(id)
            .px(px(theme::SPACE_2))
            .py(px(theme::SPACE_1))
            .rounded(px(theme::RADIUS_SM))
            .text_xs()
            .cursor_pointer()
            .when(active, |d| {
                d.bg(theme::HOVER)
                    .text_color(theme::TEXT)
                    .font_weight(FontWeight::MEDIUM)
            })
            .when(!active, |d| {
                d.text_color(theme::TEXT_MUTED)
                    .hover(|s| s.bg(theme::HOVER).text_color(theme::TEXT))
            })
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.active_tab = tab;
                if tab == PanelTab::Files {
                    this.sync_session(cx);
                }
                if tab == PanelTab::Info {
                    this.ensure_host_info(cx);
                }
                cx.notify();
            }))
    }

    fn nav_btn(
        &self,
        id: &'static str,
        label: &'static str,
        tip: &'static str,
        enabled: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .px(px(theme::SPACE_2))
            .py(px(theme::SPACE_1))
            .rounded(px(theme::RADIUS_SM))
            .text_xs()
            .when(enabled, |d| {
                d.text_color(theme::TEXT_MUTED)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::HOVER).text_color(theme::TEXT))
                    .tooltip(move |_, cx| Tooltip::text(tip, cx))
                    .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
            })
            .when(!enabled, |d| d.text_color(theme::TEXT_DISABLED))
            .child(label)
    }

    fn render_files(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let files = self.focused_files(cx);
        if files.is_none() {
            return div()
                .flex()
                .flex_col()
                .flex_1()
                .p(px(theme::SPACE_2))
                .gap(px(theme::SPACE_2))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::TEXT)
                        .child("Files"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme::TEXT_MUTED)
                        .child(
                            "Open a Local, Docker, or SSH session. Local panes browse the host \
                             filesystem; Docker panes browse the container (`docker cp` for \
                             transfers); SSH panes use SFTP.",
                        ),
                )
                .into_any_element();
        }

        let can_transfer = self.files_supports_transfer();
        let can_up = self.cwd.as_ref().is_some_and(|p| match self.files_kind {
            Some(FilesKind::Local) => local_fs::parent_path(p).is_some(),
            Some(FilesKind::Docker) => docker_fs::parent_path(p).is_some(),
            _ => parent_remote(p).is_some(),
        });
        let listing = self.listing;
        let error = self.error.clone();
        let can_reconnect = self.files_can_reconnect(cx);
        let reconnect_pane = self.focused_pane_state(cx).map(|(id, _)| id);
        let connecting_msg = error
            .as_ref()
            .is_some_and(|e| e.starts_with("Connecting"));
        let can_sudo_browse = self.browse_can_retry_sudo();
        let search_query = self.search_edit.text.clone();
        let entries = self.filtered_entries();
        let selected = self.selected.clone();
        let has_sel = !selected.is_empty();
        let path_display = if self.path_edit.text.is_empty() {
            self.cwd.clone().unwrap_or_else(|| "…".into())
        } else {
            self.path_edit.text.clone()
        };
        let path_el = if self.editing_path {
            Some(self.path_edit.into_element_bare())
        } else {
            None
        };
        let editing_path = self.editing_path;
        let search_open = self.search_open;
        let editing_search = self.editing_search;
        let search_empty = self.search_edit.text.is_empty();
        let search_el = if editing_search {
            Some(self.search_edit.into_element_bare())
        } else {
            None
        };
        let filter_active = search_open && !search_query.trim().is_empty();
        let shown = entries.len();
        let total = self.entries.len();
        let view = cx.entity();

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(theme::SPACE_1))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .child(self.nav_btn("ctx-up", "↑", "Parent folder", can_up, cx, |this, _, cx| {
                        this.go_up(cx);
                    }))
                    .child(self.nav_btn("ctx-home", "⌂", "Home", true, cx, |this, _, cx| {
                        this.go_home(cx);
                    }))
                    .child(self.nav_btn("ctx-refresh", "↻", "Refresh", true, cx, |this, _, cx| {
                        if let Some(cwd) = this.cwd.clone() {
                            this.load_dir(cwd, cx);
                        }
                    }))
                    .child(self.nav_btn(
                        "ctx-mkdir",
                        "+",
                        "New folder",
                        self.cwd.is_some(),
                        cx,
                        |this, window, cx| this.begin_new_folder(window, cx),
                    ))
                    .child(self.nav_btn(
                        "ctx-search",
                        "⌕",
                        if search_open {
                            "Close filter"
                        } else {
                            "Filter in folder"
                        },
                        self.cwd.is_some(),
                        cx,
                        |this, window, cx| this.toggle_search(window, cx),
                    ))
                    .when(search_open, |d| {
                        d.child(
                            div()
                                .id("ctx-search-bar")
                                .flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap(px(theme::SPACE_1))
                                .px(px(theme::SPACE_1))
                                .py(px(1.0))
                                .rounded(px(theme::RADIUS_SM))
                                .bg(theme::BG)
                                .border_1()
                                .border_color(if editing_search {
                                    theme::ACCENT
                                } else {
                                    theme::BORDER_SUBTLE
                                })
                                .cursor_text()
                                .child(
                                    div()
                                        .id("ctx-search-input")
                                        .relative()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .child(
                                            canvas(
                                                move |bounds, _, cx| {
                                                    view.update(cx, |this, _| {
                                                        this.search_edit_bounds = Some(bounds);
                                                    });
                                                    bounds
                                                },
                                                |_bounds, _, _, _| {},
                                            )
                                            .absolute()
                                            .size_full(),
                                        )
                                        .when_some(search_el, |d, el| d.child(el))
                                        .when(!editing_search, |d| {
                                            d.text_xs()
                                                .text_color(if search_empty {
                                                    theme::TEXT_DISABLED
                                                } else {
                                                    theme::TEXT
                                                })
                                                .child(if search_empty {
                                                    "Filter…".to_string()
                                                } else {
                                                    search_query.clone()
                                                })
                                        }),
                                )
                                .when(filter_active && !listing, |d| {
                                    d.child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .text_color(theme::TEXT_MUTED)
                                            .child(format!("{shown}/{total}")),
                                    )
                                })
                                .child(
                                    div()
                                        .id("ctx-search-close")
                                        .flex_shrink_0()
                                        .px(px(4.0))
                                        .rounded(px(theme::RADIUS_SM))
                                        .text_xs()
                                        .text_color(theme::TEXT_MUTED)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme::HOVER).text_color(theme::TEXT))
                                        .child("×")
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.close_search(cx);
                                                cx.stop_propagation();
                                            }),
                                        ),
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, event: &MouseDownEvent, window, cx| {
                                        this.begin_search_mouse_select(event, window, cx);
                                        cx.stop_propagation();
                                    }),
                                ),
                        )
                    })
                    .when(!search_open, |d| d.child(div().flex_1()))
                    .when(can_transfer, |d| {
                        d.child(self.nav_btn(
                            "ctx-download",
                            "↓",
                            "Download selected",
                            has_sel,
                            cx,
                            |this, _, cx| this.download_selected(cx),
                        ))
                        .child(self.nav_btn(
                            "ctx-upload",
                            "↑+",
                            "Upload files…",
                            true,
                            cx,
                            |this, _, cx| this.upload_file(cx),
                        ))
                        .child(self.nav_btn(
                            "ctx-upload-folder",
                            "⬆📁",
                            "Upload folder…",
                            true,
                            cx,
                            |this, _, cx| this.upload_folder(cx),
                        ))
                    }),
            )
            .child(
                div()
                    .id("ctx-path-bar")
                    .px(px(theme::SPACE_1))
                    .py(px(2.0))
                    .rounded(px(theme::RADIUS_SM))
                    .bg(theme::BG)
                    .border_1()
                    .border_color(if editing_path {
                        theme::ACCENT
                    } else {
                        theme::BORDER_SUBTLE
                    })
                    .cursor_text()
                    .overflow_hidden()
                    .when_some(path_el, |d, el| d.child(el))
                    .when(!editing_path, |d| {
                        d.text_xs()
                            .text_color(theme::TEXT_MUTED)
                            .child(path_display)
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            this.begin_path_edit(window, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, event: &MouseDownEvent, window, cx| {
                            this.open_path_bar_menu(event.position, window, cx);
                            cx.stop_propagation();
                        }),
                    ),
            )
            .when_some(self.render_prompt_bar(cx), |d, bar| d.child(bar))
            .when_some(error, |d, err| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(theme::SPACE_2))
                        .px(px(theme::SPACE_2))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(if connecting_msg {
                                    theme::TEXT_MUTED
                                } else {
                                    theme::DANGER
                                })
                                .child(err),
                        )
                        .when(can_sudo_browse, |row| {
                            row.child(
                                div()
                                    .id("ctx-files-sudo")
                                    .px(px(theme::SPACE_2))
                                    .py(px(theme::SPACE_1))
                                    .rounded(px(theme::RADIUS_SM))
                                    .text_xs()
                                    .bg(theme::ACCENT)
                                    .text_color(theme::TEXT)
                                    .cursor_pointer()
                                    .child("Retry with sudo")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.begin_browse_retry_with_sudo(window, cx);
                                    })),
                            )
                        })
                        .when(can_reconnect, |row| {
                            row.child(
                                div()
                                    .id("ctx-files-reconnect")
                                    .px(px(theme::SPACE_2))
                                    .py(px(theme::SPACE_1))
                                    .rounded(px(theme::RADIUS_SM))
                                    .text_xs()
                                    .bg(theme::ACCENT)
                                    .text_color(theme::TEXT)
                                    .cursor_pointer()
                                    .child("Reconnect")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(id) = reconnect_pane.or(this.bound_pane) {
                                            cx.emit(ContextPanelEvent::ReconnectPane(id));
                                        }
                                        this.entry_menu = None;
                                        cx.notify();
                                    })),
                            )
                        }),
                )
            })
            .when(listing, |d| {
                d.child(
                    div()
                        .px(px(theme::SPACE_2))
                        .text_xs()
                        .text_color(theme::TEXT_MUTED)
                        .child("Loading…"),
                )
            })
            .child(self.render_files_split(entries, selected, &search_query, can_transfer, cx))
            .into_any_element()
    }

    fn render_prompt_bar(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        // Transfer settings uses a centered modal overlay (see render_transfer_settings).
        if matches!(self.prompt, Some(FilesPrompt::TransferSettings(_))) {
            return None;
        }

        let prompt = self.prompt.as_ref()?;
        let title = match prompt {
            FilesPrompt::SudoPassword { user, .. } => {
                format!("Sudo password for {user}")
            }
            _ => Self::prompt_title(prompt).to_string(),
        };
        let confirm_label = match prompt {
            FilesPrompt::ConfirmDelete { name, is_dir, .. } => {
                if *is_dir {
                    format!("Delete folder “{name}”?")
                } else {
                    format!("Delete “{name}”?")
                }
            }
            FilesPrompt::ConfirmDownloadRemote { entry } => {
                let dest = self
                    .last_download_dir
                    .clone()
                    .unwrap_or_else(default_download_dir);
                format!(
                    "Download “{}” to {}?",
                    entry.name, dest
                )
            }
            FilesPrompt::SudoPassword {
                error: Some(err), ..
            } => err.clone(),
            FilesPrompt::SudoPassword { .. } => {
                "Required to copy via sudo into a temp folder, then transfer.".into()
            }
            _ => String::new(),
        };
        let confirm_is_error = matches!(
            prompt,
            FilesPrompt::SudoPassword {
                error: Some(_),
                ..
            }
        );
        let sudo_session_toggle = match prompt {
            FilesPrompt::SudoPassword {
                use_session_password,
                has_session_password: true,
                ..
            } => Some(*use_session_password),
            _ => None,
        };
        let edit_el = match prompt {
            FilesPrompt::NewFolder { edit }
            | FilesPrompt::Rename { edit, .. }
            | FilesPrompt::Chmod { edit, .. } => Some(edit.into_element()),
            FilesPrompt::SudoPassword { edit, .. } => Some(
                div()
                    .id("ctx-prompt-input")
                    .w_full()
                    .px(px(theme::SPACE_1))
                    .py(px(2.0))
                    .rounded(px(theme::RADIUS_SM))
                    .border_1()
                    .border_color(theme::BORDER)
                    .bg(theme::SIDEBAR_BG)
                    .child(edit.into_element_bare_masked())
                    .into_any_element(),
            ),
            FilesPrompt::ConfirmDelete { .. }
            | FilesPrompt::ConfirmDownloadRemote { .. }
            | FilesPrompt::TransferSettings(_) => None,
        };

        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(theme::SPACE_1))
                .px(px(theme::SPACE_1))
                .py(px(theme::SPACE_1))
                .rounded(px(theme::RADIUS_SM))
                .border_1()
                .border_color(theme::BORDER)
                .bg(theme::ELEVATED)
                .track_focus(&self.focus_handle)
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::TEXT)
                        .child(title),
                )
                .when(!confirm_label.is_empty(), |d| {
                    d.child(
                        div()
                            .text_xs()
                            .text_color(if confirm_is_error {
                                theme::DANGER
                            } else {
                                theme::TEXT_MUTED
                            })
                            .child(confirm_label),
                    )
                })
                .when_some(edit_el, |d, el| {
                    d.child(
                        div()
                            .id("ctx-prompt-input-wrap")
                            .w_full()
                            .child(el),
                    )
                })
                .when_some(sudo_session_toggle, |d, checked| {
                    d.child(
                        div()
                            .id("ctx-sudo-use-session")
                            .flex()
                            .items_center()
                            .gap(px(theme::SPACE_1))
                            .text_xs()
                            .text_color(theme::TEXT_MUTED)
                            .cursor_pointer()
                            .child(if checked { "☑" } else { "☐" })
                            .child("Try SSH session password")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(FilesPrompt::SudoPassword {
                                    use_session_password,
                                    ..
                                }) = this.prompt.as_mut()
                                {
                                    *use_session_password = !*use_session_password;
                                }
                                cx.notify();
                            })),
                    )
                })
                .child(
                    div()
                        .flex()
                        .gap(px(theme::SPACE_1))
                        .child(
                            div()
                                .id("ctx-prompt-ok")
                                .px(px(theme::SPACE_2))
                                .py(px(theme::SPACE_1))
                                .rounded(px(theme::RADIUS_SM))
                                .text_xs()
                                .bg(theme::ACCENT)
                                .text_color(theme::TEXT)
                                .cursor_pointer()
                                .child(match &self.prompt {
                                    Some(FilesPrompt::ConfirmDelete { .. }) => "Delete",
                                    Some(FilesPrompt::ConfirmDownloadRemote { .. }) => "Download",
                                    Some(FilesPrompt::TransferSettings(_)) => "Start",
                                    Some(FilesPrompt::SudoPassword { .. }) => "Retry with sudo",
                                    _ => "OK",
                                })
                                .on_click(cx.listener(|this, _, _, cx| this.submit_prompt(cx))),
                        )
                        .child(
                            div()
                                .id("ctx-prompt-cancel")
                                .px(px(theme::SPACE_2))
                                .py(px(theme::SPACE_1))
                                .rounded(px(theme::RADIUS_SM))
                                .text_xs()
                                .text_color(theme::TEXT_MUTED)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::HOVER))
                                .child("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_prompt(cx))),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Centered modal (password / Settings style) — not the cramped Files prompt bar.
    fn render_transfer_settings(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let FilesPrompt::TransferSettings(form) = self.prompt.as_ref()? else {
            return None;
        };
        let dest_label = form.dest_label();
        let is_download = form.is_download();
        let show_skip = form.show_skip_presets();
        let advanced_open = form.advanced_open;
        let focus = form.focus;
        let presets: Vec<(String, bool)> = form.exclude_presets.clone();
        let dest_empty = form.dest.text.is_empty();
        let include_empty = form.include.text.is_empty();
        let exclude_empty = form.exclude_extra.text.is_empty();
        let dest_el = form.dest.into_element();
        let include_el = form.include.into_element();
        let exclude_el = form.exclude_extra.into_element();
        let title = form.title();
        let summary = form.summary();
        let action = form.action_label();

        let field_box = |active: bool| {
            div()
                .w_full()
                .min_h(px(28.0))
                .border_1()
                .border_color(if active {
                    theme::ACCENT
                } else {
                    theme::BORDER
                })
                .rounded(px(theme::RADIUS_SM))
                .bg(theme::BG)
                .px(px(theme::SPACE_2))
                .py(px(theme::SPACE_1))
                .text_sm()
                .text_color(theme::TEXT)
        };

        let section_label = |text: &'static str| {
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::TEXT_MUTED)
                .child(text)
        };

        // Two-column skip list (WinSCP / FinalShell style), not wrapping chips.
        let mut skip_left = div().flex().flex_col().gap(px(2.0)).flex_1().min_w_0();
        let mut skip_right = div().flex().flex_col().gap(px(2.0)).flex_1().min_w_0();
        for (i, (name, on)) in presets.iter().enumerate() {
            let checked = *on;
            let label = name.clone();
            let row = div()
                .id(ElementId::Name(format!("xfer-ex-{i}").into()))
                .flex()
                .items_center()
                .gap(px(theme::SPACE_1))
                .px(px(theme::SPACE_1))
                .py(px(3.0))
                .rounded(px(theme::RADIUS_SM))
                .cursor_pointer()
                .hover(|s| s.bg(theme::HOVER))
                .child(
                    div()
                        .w(px(14.0))
                        .h(px(14.0))
                        .rounded(px(3.0))
                        .border_1()
                        .border_color(if checked {
                            theme::ACCENT
                        } else {
                            theme::BORDER
                        })
                        .bg(if checked {
                            theme::ACCENT
                        } else {
                            theme::BG
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(if checked {
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(0xffffff))
                                .child("✓")
                        } else {
                            div()
                        }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(theme::TEXT)
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(label),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(FilesPrompt::TransferSettings(form)) = this.prompt.as_mut() {
                        if let Some((_, on)) = form.exclude_presets.get_mut(i) {
                            *on = !*on;
                        }
                    }
                    cx.notify();
                }));
            if i % 2 == 0 {
                skip_left = skip_left.child(row);
            } else {
                skip_right = skip_right.child(row);
            }
        }

        Some(
            div()
                .id("xfer-settings-overlay")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .px(px(theme::SPACE_2))
                .bg(hsla(0.0, 0.0, 0.0, 0.55))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.cancel_prompt(cx);
                        cx.stop_propagation();
                    }),
                )
                .child(
                    div()
                        .id("xfer-settings-card")
                        .w_full()
                        .max_w(px(360.0))
                        .max_h(relative(0.92))
                        .overflow_y_scroll()
                        .p(px(theme::SPACE_4))
                        .rounded(px(theme::RADIUS))
                        .bg(theme::PANEL_BG)
                        .border_1()
                        .border_color(theme::BORDER)
                        .flex()
                        .flex_col()
                        .gap(px(theme::SPACE_3))
                        .shadow_md()
                        .track_focus(&self.focus_handle)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|_, _, _, cx| cx.stop_propagation()),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(theme::SPACE_1))
                                .child(
                                    div()
                                        .text_lg()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme::TEXT)
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::TEXT_MUTED)
                                        .child(summary),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(theme::SPACE_1))
                                .child(section_label(dest_label))
                                .child(
                                    div()
                                        .flex()
                                        .gap(px(theme::SPACE_1))
                                        .items_center()
                                        .child(
                                            field_box(focus == TransferField::Dest)
                                                .id("xfer-dest")
                                                .relative()
                                                .flex_1()
                                                .min_w_0()
                                                .child(dest_el)
                                                .when(dest_empty, |d| {
                                                    d.child(
                                                        div()
                                                            .absolute()
                                                            .inset_0()
                                                            .px(px(theme::SPACE_2))
                                                            .py(px(theme::SPACE_1))
                                                            .text_sm()
                                                            .text_color(theme::TEXT_DISABLED)
                                                            .child(if is_download {
                                                                "Choose a local folder…"
                                                            } else {
                                                                "Remote path…"
                                                            }),
                                                    )
                                                })
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(|this, _, _, cx| {
                                                        if let Some(
                                                            FilesPrompt::TransferSettings(form),
                                                        ) = this.prompt.as_mut()
                                                        {
                                                            form.focus = TransferField::Dest;
                                                        }
                                                        cx.notify();
                                                    }),
                                                ),
                                        )
                                        .when(is_download, |d| {
                                            d.child(
                                                div()
                                                    .id("xfer-browse")
                                                    .h(px(28.0))
                                                    .px(px(theme::SPACE_2))
                                                    .rounded(px(theme::RADIUS_SM))
                                                    .border_1()
                                                    .border_color(theme::BORDER)
                                                    .bg(theme::BG)
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_xs()
                                                    .text_color(theme::TEXT)
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(theme::HOVER))
                                                    .child("Browse…")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.browse_transfer_dest(cx);
                                                    })),
                                            )
                                        }),
                                ),
                        )
                        .when(show_skip, |d| {
                            d.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(theme::SPACE_1))
                                    .child(section_label("Skip folders"))
                                    .child(
                                        div()
                                            .flex()
                                            .gap(px(theme::SPACE_2))
                                            .child(skip_left)
                                            .child(skip_right),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .id("xfer-advanced-toggle")
                                .flex()
                                .items_center()
                                .gap(px(theme::SPACE_1))
                                .cursor_pointer()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::TEXT_MUTED)
                                        .child(if advanced_open { "▾" } else { "▸" }),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::TEXT_MUTED)
                                        .child("Advanced filters"),
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(FilesPrompt::TransferSettings(form)) =
                                        this.prompt.as_mut()
                                    {
                                        form.advanced_open = !form.advanced_open;
                                        if !form.advanced_open
                                            && form.focus != TransferField::Dest
                                        {
                                            form.focus = TransferField::Dest;
                                        }
                                    }
                                    cx.notify();
                                })),
                        )
                        .when(advanced_open, |d| {
                            d.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(theme::SPACE_2))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(theme::SPACE_1))
                                            .child(section_label("Include"))
                                            .child(
                                                field_box(focus == TransferField::Include)
                                                    .id("xfer-include")
                                                    .relative()
                                                    .child(include_el)
                                                    .when(include_empty, |box_| {
                                                        box_.child(
                                                            div()
                                                                .absolute()
                                                                .inset_0()
                                                                .px(px(theme::SPACE_2))
                                                                .py(px(theme::SPACE_1))
                                                                .text_sm()
                                                                .text_color(theme::TEXT_DISABLED)
                                                                .child("*.rs, src/**  (empty = all)"),
                                                        )
                                                    })
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, _, cx| {
                                                            if let Some(
                                                                FilesPrompt::TransferSettings(
                                                                    form,
                                                                ),
                                                            ) = this.prompt.as_mut()
                                                            {
                                                                form.focus =
                                                                    TransferField::Include;
                                                            }
                                                            cx.notify();
                                                        }),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(theme::SPACE_1))
                                            .child(section_label("Extra exclude"))
                                            .child(
                                                field_box(focus == TransferField::ExcludeExtra)
                                                    .id("xfer-exclude")
                                                    .relative()
                                                    .child(exclude_el)
                                                    .when(exclude_empty, |box_| {
                                                        box_.child(
                                                            div()
                                                                .absolute()
                                                                .inset_0()
                                                                .px(px(theme::SPACE_2))
                                                                .py(px(theme::SPACE_1))
                                                                .text_sm()
                                                                .text_color(theme::TEXT_DISABLED)
                                                                .child("*.tmp, logs/**"),
                                                        )
                                                    })
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, _, cx| {
                                                            if let Some(
                                                                FilesPrompt::TransferSettings(
                                                                    form,
                                                                ),
                                                            ) = this.prompt.as_mut()
                                                            {
                                                                form.focus =
                                                                    TransferField::ExcludeExtra;
                                                            }
                                                            cx.notify();
                                                        }),
                                                    ),
                                            ),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(theme::SPACE_2))
                                .pt(px(theme::SPACE_1))
                                .child(
                                    div()
                                        .id("ctx-prompt-cancel")
                                        .h(px(30.0))
                                        .px(px(theme::SPACE_3))
                                        .rounded(px(theme::RADIUS_SM))
                                        .flex()
                                        .items_center()
                                        .text_sm()
                                        .text_color(theme::TEXT_MUTED)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme::HOVER).text_color(theme::TEXT))
                                        .child("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.cancel_prompt(cx)
                                        })),
                                )
                                .child(
                                    div()
                                        .id("ctx-prompt-ok")
                                        .h(px(30.0))
                                        .px(px(theme::SPACE_3))
                                        .rounded(px(theme::RADIUS_SM))
                                        .flex()
                                        .items_center()
                                        .bg(theme::ACCENT)
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(0xffffff))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme::ACCENT.opacity(0.85)))
                                        .child(action)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.submit_prompt(cx)
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    fn browse_transfer_dest(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("Download to folder…")
                .pick_folder()
                .await;
            let Some(handle) = picked else {
                return;
            };
            let path = handle.path().to_string_lossy().into_owned();
            this.update(cx, |this, cx| {
                if let Some(FilesPrompt::TransferSettings(form)) = this.prompt.as_mut() {
                    form.dest = RenameEdit::new(path);
                    form.focus = TransferField::Dest;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// File list + Transfers with a draggable vertical sash.
    fn render_files_split(
        &self,
        entries: Vec<RemoteEntry>,
        selected: HashSet<String>,
        search_query: &str,
        accept_drops: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let list_ratio = self.list_ratio.clamp(0.35, 0.9);
        let view = cx.entity();
        let query = search_query.trim().to_string();
        let no_matches = entries.is_empty() && !query.is_empty();
        let panel_w = self
            .files_body_bounds
            .map(|b| f32::from(b.size.width))
            .filter(|w| *w > 1.0)
            .unwrap_or_else(|| self.store.read(cx).ui_state.context_panel_width);
        let cols = details_columns(panel_w);
        let sort_field = self.sort_field;
        let sort_asc = self.sort_asc;

        div()
            .id("ctx-files-body")
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                canvas(
                    move |bounds, _, cx| {
                        view.update(cx, |this, cx| {
                            let prev = this
                                .files_body_bounds
                                .map(|b| f32::from(b.size.width));
                            this.files_body_bounds = Some(bounds);
                            let w = f32::from(bounds.size.width);
                            let crossed = prev.is_none_or(|p| {
                                details_columns(p).mtime != details_columns(w).mtime
                                    || details_columns(p).kind != details_columns(w).kind
                                    || details_columns(p).ext != details_columns(w).ext
                            });
                            if crossed {
                                cx.notify();
                            }
                        });
                        bounds
                    },
                    |_bounds, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(
                div()
                    .id("ctx-file-list")
                    .h(relative(list_ratio))
                    .w_full()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .border_1()
                    .border_color(theme::BORDER_SUBTLE)
                    .rounded(px(theme::RADIUS_SM))
                    .when(accept_drops, |d| {
                        d.drag_over::<ExternalPaths>(|style, _, _, _| {
                            style.bg(theme::ACCENT.opacity(0.2))
                        })
                        .can_drop(|dragged: &dyn std::any::Any, _, _| {
                            dragged.is::<ExternalPaths>()
                        })
                        .on_drop(cx.listener(
                            move |this, paths: &ExternalPaths, _, cx| {
                                if !this.files_supports_transfer() {
                                    return;
                                }
                                let Some(cwd) = this.cwd.clone() else {
                                    this.error = Some("Open a remote folder first".into());
                                    cx.notify();
                                    return;
                                };
                                let pane_id = match this.files_kind {
                                    Some(FilesKind::Sftp) => {
                                        let Some((pane_id, _)) = this.focused_sftp(cx) else {
                                            return;
                                        };
                                        pane_id
                                    }
                                    Some(FilesKind::Docker) => {
                                        let Some((pane_id, _)) =
                                            this.focused_docker_container(cx)
                                        else {
                                            return;
                                        };
                                        pane_id
                                    }
                                    _ => return,
                                };
                                let locals: Vec<PathBuf> = paths.paths().to_vec();
                                if locals.is_empty() {
                                    return;
                                }
                                let _ = cwd; // file-only uploads use cwd; folders open settings
                                this.begin_transfer_upload(pane_id, locals, cx);
                            },
                        ))
                    })
                    .child(self.render_details_header(cols, sort_field, sort_asc, cx))
                    .child(
                        div()
                            .id("ctx-file-list-scroll")
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_y_scroll()
                            .when(no_matches, |d| {
                                d.child(
                                    div()
                                        .px(px(theme::SPACE_2))
                                        .py(px(theme::SPACE_2))
                                        .text_xs()
                                        .text_color(theme::TEXT_MUTED)
                                        .child("No matches"),
                                )
                            })
                            .children(entries.into_iter().map(|entry| {
                                let path = entry.path.clone();
                                let is_sel = selected.contains(&path);
                                let icon = file_icon::entry_icon(&entry.name, entry.is_dir);
                                let size = if entry.is_dir {
                                    String::new()
                                } else {
                                    format_size(entry.size)
                                };
                                let mtime = format_mtime(entry.mtime);
                                let kind = entry_kind_label(&entry);
                                let ext = if entry.is_dir {
                                    String::new()
                                } else {
                                    entry_extension(&entry.name)
                                };
                                let entry_click = entry.clone();
                                let name_el = highlighted_entry_name(&entry.name, &query);
                                div()
                                    .id(SharedString::from(format!("file-{path}")))
                                    .flex()
                                    .items_center()
                                    .gap(px(theme::SPACE_1))
                                    .px(px(theme::SPACE_2))
                                    .py(px(theme::SPACE_1))
                                    .cursor_pointer()
                                    .when(is_sel, |d| d.bg(theme::HOVER))
                                    .hover(|s| s.bg(theme::HOVER))
                                    .child(icon)
                                    .child(name_el)
                                    .when(cols.mtime, |d| {
                                        d.child(
                                            div()
                                                .w(px(column_width(SortField::Mtime)))
                                                .flex_shrink_0()
                                                .text_xs()
                                                .text_color(theme::TEXT_MUTED)
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .child(mtime),
                                        )
                                    })
                                    .when(cols.kind, |d| {
                                        d.child(
                                            div()
                                                .w(px(column_width(SortField::Kind)))
                                                .flex_shrink_0()
                                                .text_xs()
                                                .text_color(theme::TEXT_MUTED)
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .child(kind),
                                        )
                                    })
                                    .when(cols.ext, |d| {
                                        d.child(
                                            div()
                                                .w(px(column_width(SortField::Ext)))
                                                .flex_shrink_0()
                                                .text_xs()
                                                .text_color(theme::TEXT_MUTED)
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .child(ext),
                                        )
                                    })
                                    .child(
                                        div()
                                            .w(px(column_width(SortField::Size)))
                                            .flex_shrink_0()
                                            .text_xs()
                                            .text_color(theme::TEXT_MUTED)
                                            .child(size),
                                    )
                                    .on_mouse_down(
                                        MouseButton::Right,
                                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                            if this.selected.contains(&path) {
                                                this.selection_anchor = Some(path.clone());
                                            } else {
                                                this.select_only_file(path.clone());
                                            }
                                            this.transfer_menu = None;
                                            this.entry_menu = Some(EntryMenu {
                                                path: path.clone(),
                                                position: event.position,
                                                compress_open: false,
                                            });
                                            cx.notify();
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                                        this.entry_menu = None;
                                        if event.click_count() >= 2 {
                                            this.select_only_file(entry_click.path.clone());
                                            this.enter_or_download(entry_click.clone(), cx);
                                        } else {
                                            this.select_file_click(
                                                entry_click.path.clone(),
                                                event.modifiers(),
                                            );
                                        }
                                        cx.notify();
                                    }))
                            })),
                    ),
            )
            .child(
                div()
                    .id("ctx-files-sash")
                    .h(px(4.0))
                    .w_full()
                    .flex_shrink_0()
                    .cursor(CursorStyle::ResizeRow)
                    .bg(theme::BORDER)
                    .hover(|s| s.bg(theme::ACCENT))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.files_sash_drag = true;
                            cx.notify();
                        }),
                    ),
            )
            .child(self.render_transfers(1.0 - list_ratio, cx))
    }

    fn render_details_header(
        &self,
        cols: DetailsColumns,
        sort_field: SortField,
        sort_asc: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .gap(px(theme::SPACE_1))
            .px(px(theme::SPACE_2))
            .py(px(2.0))
            .flex_shrink_0()
            .border_b_1()
            .border_color(theme::BORDER_SUBTLE)
            .child(div().w(px(16.0)).flex_shrink_0())
            .child(self.sort_header_btn(
                "ctx-sort-name",
                SortField::Name,
                sort_field,
                sort_asc,
                true,
                cx,
            ))
            .when(cols.mtime, |d| {
                d.child(self.sort_header_btn(
                    "ctx-sort-mtime",
                    SortField::Mtime,
                    sort_field,
                    sort_asc,
                    false,
                    cx,
                ))
            })
            .when(cols.kind, |d| {
                d.child(self.sort_header_btn(
                    "ctx-sort-kind",
                    SortField::Kind,
                    sort_field,
                    sort_asc,
                    false,
                    cx,
                ))
            })
            .when(cols.ext, |d| {
                d.child(self.sort_header_btn(
                    "ctx-sort-ext",
                    SortField::Ext,
                    sort_field,
                    sort_asc,
                    false,
                    cx,
                ))
            })
            .child(self.sort_header_btn(
                "ctx-sort-size",
                SortField::Size,
                sort_field,
                sort_asc,
                false,
                cx,
            ))
    }

    fn sort_header_btn(
        &self,
        id: &'static str,
        field: SortField,
        active: SortField,
        asc: bool,
        flex_name: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_active = active == field;
        let arrow = if is_active {
            if asc { " ↑" } else { " ↓" }
        } else {
            ""
        };
        let label = format!("{}{arrow}", field.label());
        let width = column_width(field);
        div()
            .id(id)
            .when(flex_name, |d| d.flex_1().min_w_0())
            .when(!flex_name, |d| d.w(px(width)).flex_shrink_0())
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(if is_active {
                theme::TEXT
            } else {
                theme::TEXT_MUTED
            })
            .cursor_pointer()
            .hover(|s| s.text_color(theme::TEXT))
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_sort(field, cx);
                cx.stop_propagation();
            }))
    }

    fn render_transfers(&self, height_ratio: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let transfers = self.current_transfers();
        let has_transfers = !transfers.is_empty();
        div()
            .id("ctx-transfers")
            .h(relative(height_ratio.clamp(0.1, 0.65)))
            .w_full()
            .flex()
            .flex_col()
            .min_h_0()
            .overflow_y_scroll()
            .pt(px(theme::SPACE_1))
            .gap(px(2.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(theme::SPACE_1))
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::TEXT_MUTED)
                            .child("Transfers"),
                    )
                    .when(has_transfers, |d| {
                        d.child(
                            div()
                                .id("ctx-transfers-clear")
                                .px(px(theme::SPACE_1))
                                .rounded(px(theme::RADIUS_SM))
                                .text_xs()
                                .text_color(theme::TEXT_MUTED)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::HOVER).text_color(theme::TEXT))
                                .child("Clear")
                                .tooltip(|_, cx| Tooltip::text("Clear all transfers", cx))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clear_transfers();
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .when(transfers.is_empty(), |d| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(theme::TEXT_DISABLED)
                        .child("No transfers yet"),
                )
            })
            .children(transfers.iter().map(|row| {
                let id = row.id;
                let arrow = match row.direction {
                    TransferDir::Download => "↓",
                    TransferDir::Upload => "↑",
                };
                let status = transfer_status_label(row);
                let fail_detail = match &row.status {
                    TransferStatus::Failed(msg)
                        if !msg.is_empty()
                            && !msg.eq_ignore_ascii_case("cancelled")
                            && !msg.eq_ignore_ascii_case("canceled") =>
                    {
                        Some(msg.clone())
                    }
                    _ => None,
                };
                let can_sudo = Self::transfer_can_retry_sudo(row);
                let tip = fail_detail.clone();
                let color = match &row.status {
                    TransferStatus::Failed(_) => theme::DANGER,
                    TransferStatus::Done { .. } => theme::ICON_LOCAL,
                    TransferStatus::Queued => theme::TEXT_DISABLED,
                    _ => theme::TEXT_MUTED,
                };
                div()
                    .id(SharedString::from(format!("xfer-{id}")))
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .px(px(2.0))
                    .py(px(1.0))
                    .rounded(px(theme::RADIUS_SM))
                    .text_xs()
                    .hover(|s| s.bg(theme::HOVER))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            this.transfer_menu = Some(TransferMenu {
                                id,
                                position: event.position,
                            });
                            cx.notify();
                            cx.stop_propagation();
                        }),
                    )
                    .when_some(tip, |d, tip| {
                        d.tooltip(move |_, cx| Tooltip::text(tip.clone(), cx))
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(theme::SPACE_1))
                            .child(
                                div()
                                    .text_color(theme::TEXT_MUTED)
                                    .flex_shrink_0()
                                    .child(arrow),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_color(theme::TEXT)
                                    .overflow_hidden()
                                    .child(row.label.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .text_color(color)
                                    .child(status),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("xfer-rm-{id}")))
                                    .flex_shrink_0()
                                    .px(px(4.0))
                                    .rounded(px(theme::RADIUS_SM))
                                    .text_color(theme::TEXT_MUTED)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme::HOVER).text_color(theme::TEXT))
                                    .child("×")
                                    .tooltip(|_, cx| Tooltip::text("Remove", cx))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_transfer(id);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .when_some(fail_detail, |d, detail| {
                        d.child(
                            div()
                                .pl(px(14.0))
                                .pr(px(4.0))
                                .text_xs()
                                .text_color(theme::DANGER)
                                .child(detail),
                        )
                    })
                    .when(can_sudo, |d| {
                        d.child(
                            div()
                                .id(SharedString::from(format!("xfer-sudo-{id}")))
                                .pl(px(14.0))
                                .pr(px(4.0))
                                .text_xs()
                                .text_color(theme::ACCENT)
                                .cursor_pointer()
                                .hover(|s| s.text_color(theme::TEXT))
                                .child("Retry with sudo")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.begin_retry_with_sudo(id, window, cx);
                                })),
                        )
                    })
            }))
    }

    fn render_transfer_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.transfer_menu.as_ref()?;
        let id = menu.id;
        let position = menu.position;
        let row = self.find_transfer(id)?;
        let can_reveal = row
            .local_path
            .as_ref()
            .is_some_and(|p| p.exists());
        let fail_msg = match &row.status {
            TransferStatus::Failed(msg)
                if !msg.is_empty()
                    && !msg.eq_ignore_ascii_case("cancelled")
                    && !msg.eq_ignore_ascii_case("canceled") =>
            {
                Some(msg.clone())
            }
            _ => None,
        };
        let can_copy_error = fail_msg.is_some();
        let can_sudo = Self::transfer_can_retry_sudo(row);

        Some(
            deferred(
                anchored()
                    .position(position)
                    .anchor(Corner::TopLeft)
                    .snap_to_window_with_margin(Edges {
                        top: px(4.0),
                        right: px(4.0),
                        bottom: px(4.0),
                        left: px(4.0),
                    })
                    .child(
                        div()
                            .min_w(px(180.0))
                            .p(px(theme::SPACE_1))
                            .rounded(px(theme::RADIUS))
                            .bg(theme::ELEVATED)
                            .border_1()
                            .border_color(theme::BORDER)
                            .shadow_md()
                            .occlude()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(self.transfer_menu_item(
                                "xfer-ctx-reveal",
                                "Reveal in File Explorer",
                                can_reveal,
                                cx,
                                move |this, _, _cx| {
                                    this.reveal_transfer(id);
                                },
                            ))
                            .child(self.transfer_menu_item(
                                "xfer-ctx-sudo",
                                "Retry with sudo",
                                can_sudo,
                                cx,
                                move |this, window, cx| {
                                    this.begin_retry_with_sudo(id, window, cx);
                                },
                            ))
                            .child(self.transfer_menu_item(
                                "xfer-ctx-copy-error",
                                "Copy error",
                                can_copy_error,
                                cx,
                                move |this, _, cx| {
                                    if let Some(msg) = this
                                        .find_transfer(id)
                                        .and_then(|r| match &r.status {
                                            TransferStatus::Failed(m) => Some(m.clone()),
                                            _ => None,
                                        })
                                    {
                                        cx.write_to_clipboard(ClipboardItem::new_string(msg));
                                    }
                                    this.transfer_menu = None;
                                    cx.notify();
                                },
                            ))
                            .child(self.transfer_menu_item(
                                "xfer-ctx-remove",
                                "Remove",
                                true,
                                cx,
                                move |this, _, cx| {
                                    this.remove_transfer(id);
                                    cx.notify();
                                },
                            )),
                    ),
            )
            .into_any_element(),
        )
    }

    fn render_path_bar_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.path_bar_menu.as_ref()?;
        let position = menu.position;
        let has_text = !self.path_edit.text.is_empty();
        let can_paste = cx
            .read_from_clipboard()
            .and_then(|i| i.text())
            .is_some_and(|t| !t.replace('\r', "").replace('\n', "").is_empty());
        let can_copy_cwd = self
            .cwd
            .as_ref()
            .is_some_and(|s| !s.is_empty())
            || has_text;
        let cwd_for_host = self
            .cwd
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.path_edit.text.clone());
        let host_path = self.docker_host_path_for(&cwd_for_host);

        Some(
            deferred(
                anchored()
                    .position(position)
                    .anchor(Corner::TopLeft)
                    .snap_to_window_with_margin(Edges {
                        top: px(4.0),
                        right: px(4.0),
                        bottom: px(4.0),
                        left: px(4.0),
                    })
                    .child(
                        div()
                            .min_w(px(140.0))
                            .p(px(theme::SPACE_1))
                            .rounded(px(theme::RADIUS))
                            .bg(theme::ELEVATED)
                            .border_1()
                            .border_color(theme::BORDER)
                            .shadow_md()
                            .occlude()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(self.transfer_menu_item(
                                "path-ctx-cut",
                                "Cut",
                                has_text,
                                cx,
                                |this, _, cx| this.path_bar_cut(cx),
                            ))
                            .child(self.transfer_menu_item(
                                "path-ctx-copy",
                                "Copy",
                                has_text,
                                cx,
                                |this, _, cx| this.path_bar_copy(cx),
                            ))
                            .child(self.transfer_menu_item(
                                "path-ctx-paste",
                                "Paste",
                                can_paste,
                                cx,
                                |this, _, cx| this.path_bar_paste(cx),
                            ))
                            .child(self.transfer_menu_item(
                                "path-ctx-select-all",
                                "Select All",
                                has_text,
                                cx,
                                |this, _, cx| this.path_bar_select_all(cx),
                            ))
                            .child(self.transfer_menu_item(
                                "path-ctx-copy-path",
                                "Copy path",
                                can_copy_cwd,
                                cx,
                                |this, _, cx| this.path_bar_copy_cwd(cx),
                            ))
                            .when(host_path.is_some(), |d| {
                                d.child(self.transfer_menu_item(
                                    "path-ctx-copy-host-path",
                                    "Copy host path",
                                    true,
                                    cx,
                                    |this, _, cx| this.path_bar_copy_host_path(cx),
                                ))
                            }),
                    ),
            )
            .into_any_element(),
        )
    }

    fn render_entry_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.entry_menu.as_ref()?;
        let path = menu.path.clone();
        let path_for_copy = path.clone();
        let path_for_host = path.clone();
        let path_for_reveal = path.clone();
        let position = menu.position;
        let compress_open = menu.compress_open;
        let entry = self.entries.iter().find(|e| e.path == path)?;
        let is_dir = entry.is_dir;
        let is_local = self.files_kind == Some(FilesKind::Local);
        let host_path = self.docker_host_path_for(&path);

        Some(
            deferred(
                anchored()
                    .position(position)
                    .anchor(Corner::TopLeft)
                    .snap_to_window_with_margin(Edges {
                        top: px(4.0),
                        right: px(4.0),
                        bottom: px(4.0),
                        left: px(4.0),
                    })
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(theme::SPACE_1))
                            .occlude()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(
                                div()
                                    .min_w(px(180.0))
                                    .p(px(theme::SPACE_1))
                                    .rounded(px(theme::RADIUS))
                                    .bg(theme::ELEVATED)
                                    .border_1()
                                    .border_color(theme::BORDER)
                                    .shadow_md()
                                    .child(self.transfer_menu_item(
                                        "file-ctx-copy-path",
                                        "Copy path",
                                        true,
                                        cx,
                                        move |this, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                path_for_copy.clone(),
                                            ));
                                            this.entry_menu = None;
                                        },
                                    ))
                                    .when(host_path.is_some(), |d| {
                                        let host = host_path.clone().unwrap_or_default();
                                        d.child(self.transfer_menu_item(
                                            "file-ctx-copy-host-path",
                                            "Copy host path",
                                            true,
                                            cx,
                                            move |this, _, cx| {
                                                let text = this
                                                    .docker_host_path_for(&path_for_host)
                                                    .unwrap_or_else(|| host.clone());
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    text,
                                                ));
                                                cx.emit(ContextPanelEvent::Toast(
                                                    "Copied host path".into(),
                                                ));
                                                this.entry_menu = None;
                                            },
                                        ))
                                    })
                                    .when(!is_dir && is_local, |d| {
                                        d.child(self.transfer_menu_item(
                                            "file-ctx-open",
                                            "Open",
                                            true,
                                            cx,
                                            |this, _, cx| {
                                                this.entry_menu = None;
                                                this.open_selected(cx);
                                            },
                                        ))
                                    })
                                    .child(self.transfer_menu_item(
                                        "file-ctx-new",
                                        "New folder…",
                                        true,
                                        cx,
                                        |this, window, cx| this.begin_new_folder(window, cx),
                                    ))
                                    .child(self.transfer_menu_item(
                                        "file-ctx-rename",
                                        "Rename…",
                                        true,
                                        cx,
                                        |this, window, cx| this.begin_rename_selected(window, cx),
                                    ))
                                    .child(self.transfer_menu_item(
                                        "file-ctx-chmod",
                                        "Permissions…",
                                        true,
                                        cx,
                                        |this, window, cx| this.begin_chmod_selected(window, cx),
                                    ))
                                    .child(self.transfer_menu_item(
                                        "file-ctx-delete",
                                        "Delete…",
                                        true,
                                        cx,
                                        |this, _, cx| this.begin_delete_selected(cx),
                                    ))
                                    .child(self.compress_menu_toggle(compress_open, cx))
                                    .when(is_local, |d| {
                                        d.child(self.transfer_menu_item(
                                            "file-ctx-reveal",
                                            "Reveal in File Explorer",
                                            true,
                                            cx,
                                            move |this, _, _cx| {
                                                let _ = platform::reveal_in_file_manager(
                                                    Path::new(&path_for_reveal),
                                                );
                                                this.entry_menu = None;
                                            },
                                        ))
                                    })
                                    .when(!is_local, |d| {
                                        d.child(self.transfer_menu_item(
                                            "file-ctx-download",
                                            "Download",
                                            true,
                                            cx,
                                            |this, _, cx| this.download_selected(cx),
                                        ))
                                    }),
                            )
                            .when(compress_open, |d| {
                                d.child(self.compress_format_flyout(path, is_dir, cx))
                            }),
                    ),
            )
            .into_any_element(),
        )
    }

    fn compress_menu_toggle(&self, open: bool, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("file-ctx-compress-toggle")
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .px(px(theme::SPACE_2))
            .py(px(theme::SPACE_1))
            .rounded(px(theme::RADIUS_SM))
            .text_sm()
            .text_color(theme::TEXT)
            .cursor_pointer()
            .when(open, |d| d.bg(theme::HOVER))
            .hover(|s| s.bg(theme::HOVER))
            .child("Compress")
            .child(
                div()
                    .text_xs()
                    .text_color(theme::TEXT_MUTED)
                    .child("▸"),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(menu) = this.entry_menu.as_mut() {
                    menu.compress_open = !menu.compress_open;
                }
                cx.notify();
                cx.stop_propagation();
            }))
    }

    fn compress_format_flyout(
        &self,
        path: String,
        is_dir: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let path_zip = path.clone();
        let path_tar = path.clone();
        let path_targz = path.clone();
        let path_gzip = path;

        div()
            .id("file-ctx-compress-flyout")
            .min_w(px(120.0))
            .p(px(theme::SPACE_1))
            .rounded(px(theme::RADIUS))
            .bg(theme::ELEVATED)
            .border_1()
            .border_color(theme::BORDER)
            .shadow_md()
            .child(self.transfer_menu_item(
                "file-ctx-zip",
                "Zip",
                true,
                cx,
                move |this, _, cx| {
                    this.start_compress(path_zip.clone(), CompressFormat::Zip, cx)
                },
            ))
            .child(self.transfer_menu_item(
                "file-ctx-tar",
                "Tar",
                true,
                cx,
                move |this, _, cx| {
                    this.start_compress(path_tar.clone(), CompressFormat::Tar, cx)
                },
            ))
            .child(self.transfer_menu_item(
                "file-ctx-targz",
                "Tar.gz",
                true,
                cx,
                move |this, _, cx| {
                    this.start_compress(path_targz.clone(), CompressFormat::TarGz, cx)
                },
            ))
            .when(!is_dir, |d| {
                d.child(self.transfer_menu_item(
                    "file-ctx-gzip",
                    "Gzip",
                    true,
                    cx,
                    move |this, _, cx| {
                        this.start_compress(path_gzip.clone(), CompressFormat::Gzip, cx)
                    },
                ))
            })
    }

    fn transfer_menu_item(
        &self,
        id: &'static str,
        label: &'static str,
        enabled: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .w_full()
            .px(px(theme::SPACE_2))
            .py(px(theme::SPACE_1))
            .rounded(px(theme::RADIUS_SM))
            .text_sm()
            .when(enabled, |d| {
                d.text_color(theme::TEXT)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::HOVER))
            })
            .when(!enabled, |d| d.text_color(theme::TEXT_DISABLED))
            .child(label)
            .on_click(cx.listener(move |this, _, window, cx| {
                if !enabled {
                    return;
                }
                on_click(this, window, cx);
                this.transfer_menu = None;
                this.entry_menu = None;
                this.path_bar_menu = None;
                cx.notify();
            }))
    }

    fn refresh_host_info(&mut self, cx: &mut Context<Self>) {
        let Some((pane_id, kind, sftp)) = self.focused_files(cx) else {
            // SSH connecting without SFTP yet, or no pane — try SSH via focused pane sftp only.
            let tab = self.tabs.read(cx).active_tab();
            let pane = tab.and_then(|t| t.focused_pane());
            let Some(pane) = pane else {
                self.host_info_error = Some("No session open".into());
                cx.notify();
                return;
            };
            if let Some(sftp) = pane.ssh_sftp.clone() {
                self.start_ssh_host_probe(pane.id, sftp, cx);
                return;
            }
            // Local without going through focused_files? use profile kind.
            if pane.kind.is_docker_local() || pane.kind.is_docker_ssh() {
                self.start_docker_host_probe(pane.id, cx);
                return;
            }
            let is_local = pane.kind.is_local()
                || pane.profile_id.is_some_and(|pid| {
                    self.store
                        .read(cx)
                        .workspace
                        .find_profile(pid)
                        .is_some_and(|p| p.kind.is_local() && !p.kind.is_docker_local())
                });
            if is_local {
                self.start_local_host_probe(pane.id, cx);
            } else {
                self.host_info_error = Some("Connect SSH to refresh host info".into());
                cx.notify();
            }
            return;
        };
        match kind {
            FilesKind::Local => self.start_local_host_probe(pane_id, cx),
            FilesKind::Docker => self.start_docker_host_probe(pane_id, cx),
            FilesKind::Sftp => {
                if let Some(sftp) = sftp {
                    self.start_ssh_host_probe(pane_id, sftp, cx);
                } else {
                    self.host_info_error = Some("SFTP unavailable".into());
                    cx.notify();
                }
            }
        }
    }

    /// Load host info when entering Info or after pane change (no auto interval).
    fn ensure_host_info(&mut self, cx: &mut Context<Self>) {
        let pane_id = self
            .tabs
            .read(cx)
            .active_tab()
            .and_then(|t| t.focused_pane())
            .map(|p| p.id);
        let Some(pane_id) = pane_id else {
            self.host_info = None;
            self.host_info_pane = None;
            self.host_info_error = Some("No session open".into());
            return;
        };
        // Wait only for a probe of *this* pane. A stale Local probe must not block SSH.
        if self.host_info_loading && self.host_info_pane == Some(pane_id) {
            return;
        }
        if self.host_info.is_some() && self.host_info_pane == Some(pane_id) {
            return;
        }
        self.refresh_host_info(cx);
    }

    fn begin_host_info_probe(&mut self, pane_id: Uuid) -> u64 {
        self.host_info_gen = self.host_info_gen.wrapping_add(1);
        self.host_info_loading = true;
        self.host_info_error = None;
        self.host_info_pane = Some(pane_id);
        self.host_info_gen
    }

    /// Apply a probe reply only when it still matches the active focused pane.
    fn apply_host_info_result(
        &mut self,
        probe_gen: u64,
        pane_id: Uuid,
        result: Result<HostSnapshot, String>,
        cx: &mut Context<Self>,
    ) {
        if probe_gen != self.host_info_gen {
            return;
        }
        let focused = self
            .tabs
            .read(cx)
            .active_tab()
            .and_then(|t| t.focused_pane())
            .map(|p| p.id);
        if focused != Some(pane_id) {
            // Latest probe for a pane that is no longer focused — drop the reply,
            // clear the spinner so Info is not stuck on Loading.
            self.host_info_loading = false;
            cx.notify();
            return;
        }
        self.host_info_loading = false;
        match result {
            Ok(snap) => {
                self.host_info = Some(snap);
                self.host_info_error = None;
            }
            Err(err) => {
                self.host_info_error = Some(err);
            }
        }
        cx.notify();
    }

    fn start_local_host_probe(&mut self, pane_id: Uuid, cx: &mut Context<Self>) {
        let probe_gen = self.begin_host_info_probe(pane_id);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { host_info::collect_local() })
                .await;
            this.update(cx, |this, cx| {
                this.apply_host_info_result(
                    probe_gen,
                    pane_id,
                    result.map_err(|err| format!("{err:#}")),
                    cx,
                );
            })
            .ok();
        })
        .detach();
    }

    fn start_docker_host_probe(&mut self, pane_id: Uuid, cx: &mut Context<Self>) {
        let Some((_, container, sftp)) = self.focused_docker(cx) else {
            self.host_info_error = Some("Docker container unavailable".into());
            cx.notify();
            return;
        };
        let probe_gen = self.begin_host_info_probe(pane_id);
        cx.notify();
        if let Some(sftp) = sftp {
            let (tx, rx) = flume::bounded(1);
            if sftp
                .request(SftpRequest::DockerProbe {
                    container,
                    reply: tx,
                })
                .is_err()
            {
                if probe_gen == self.host_info_gen {
                    self.host_info_loading = false;
                    self.host_info_error = Some("SSH session unavailable".into());
                }
                cx.notify();
                return;
            }
            cx.spawn(async move |this, cx| {
                let result = rx.recv_async().await;
                this.update(cx, |this, cx| {
                    let mapped = match result {
                        Ok(Ok(snap)) => Ok(snap),
                        Ok(Err(err)) => Err(format!("{err:#}")),
                        Err(_) => Err("Host probe cancelled".into()),
                    };
                    this.apply_host_info_result(probe_gen, pane_id, mapped, cx);
                })
                .ok();
            })
            .detach();
            return;
        }
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { docker_fs::container_snapshot(&container) })
                .await;
            this.update(cx, |this, cx| {
                this.apply_host_info_result(
                    probe_gen,
                    pane_id,
                    result.map_err(|err| format!("{err:#}")),
                    cx,
                );
            })
            .ok();
        })
        .detach();
    }

    fn start_ssh_host_probe(&mut self, pane_id: Uuid, sftp: SftpHandle, cx: &mut Context<Self>) {
        let probe_gen = self.begin_host_info_probe(pane_id);
        cx.notify();
        let (tx, rx) = flume::bounded(1);
        if sftp
            .request(SftpRequest::HostProbe { reply: tx })
            .is_err()
        {
            if probe_gen == self.host_info_gen {
                self.host_info_loading = false;
                self.host_info_error = Some("SSH session unavailable".into());
            }
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            let result = rx.recv_async().await;
            this.update(cx, |this, cx| {
                let mapped = match result {
                    Ok(Ok(snap)) => Ok(snap),
                    Ok(Err(err)) => Err(format!("{err:#}")),
                    Err(_) => Err("Host probe cancelled".into()),
                };
                this.apply_host_info_result(probe_gen, pane_id, mapped, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Monospace Info cell: click copies the value (same pattern as status-bar cwd).
    fn info_copy_cell(
        cx: &mut Context<Self>,
        id: SharedString,
        text: String,
        muted: bool,
        flex: bool,
    ) -> impl IntoElement {
        let placeholder = text.is_empty() || text == "—";
        let display = if text.is_empty() {
            "—".to_string()
        } else {
            text
        };
        let tip = format!("{display}\nClick to copy");
        let copy = display.clone();
        let color = if muted {
            theme::TEXT_MUTED
        } else {
            theme::TEXT
        };
        div()
            .id(id)
            .min_w_0()
            .when(flex, |d| d.flex_1())
            .text_xs()
            .font_family("Consolas")
            .text_color(color)
            .overflow_hidden()
            .when(!placeholder, |d| {
                d.cursor_pointer()
                    .rounded(px(theme::RADIUS_SM))
                    .hover(|s| s.bg(theme::HOVER))
                    .tooltip(move |_, cx| Tooltip::text(tip.clone(), cx))
                    .on_click(cx.listener(move |_this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                        cx.emit(ContextPanelEvent::Toast("Copied".into()));
                    }))
            })
            .child(display)
    }

    fn render_info(&mut self, cx: &mut Context<Self>) -> AnyElement {
        self.ensure_host_info(cx);

        let loading = self.host_info_loading;
        let err = self.host_info_error.clone();
        let snap = self.host_info.clone();
        let info_title = if snap.as_ref().is_some_and(|s| s.is_docker) {
            "Container"
        } else {
            "Host"
        };
        let refresh_tip = if snap.as_ref().is_some_and(|s| s.is_docker) {
            "Refresh container info"
        } else {
            "Refresh host info"
        };

        // Industry pattern (narrow side panel): label+% · full-width continuous meter · used/total.
        // Severity on the fill (≥90% danger) — same idea as Activity Monitor / Task Manager.
        fn resource_meter(label: String, used: u64, total: u64, ratio: f32) -> Div {
            let ratio = ratio.clamp(0.0, 1.0);
            let pct = (ratio * 100.0) as u32;
            let fill = if ratio >= 0.9 {
                theme::DANGER
            } else {
                theme::ACCENT
            };
            let pct_color = if ratio >= 0.9 {
                theme::DANGER
            } else {
                theme::TEXT
            };
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(theme::SPACE_1))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme::TEXT_MUTED)
                                .child(label),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pct_color)
                                .child(format!("{pct}%")),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(6.0))
                        .rounded(px(3.0))
                        .bg(theme::BORDER_SUBTLE)
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .rounded(px(3.0))
                                .bg(fill)
                                .w(relative(ratio)),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme::TEXT_MUTED)
                        .child(format!(
                            "{} / {}",
                            host_info::format_bytes(used),
                            host_info::format_bytes(total)
                        )),
                )
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(theme::SPACE_2))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(theme::SPACE_1))
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::TEXT_MUTED)
                            .child(info_title),
                    )
                    .child(
                        div()
                            .id("ctx-info-refresh")
                            .px(px(theme::SPACE_2))
                            .py(px(theme::SPACE_1))
                            .rounded(px(theme::RADIUS_SM))
                            .text_xs()
                            .text_color(if loading {
                                theme::TEXT_DISABLED
                            } else {
                                theme::TEXT_MUTED
                            })
                            .when(!loading, |d| {
                                d.cursor_pointer()
                                    .hover(|s| s.bg(theme::HOVER).text_color(theme::TEXT))
                            })
                            .child(if loading { "…" } else { "↻" })
                            .tooltip(move |_, cx| Tooltip::text(refresh_tip, cx))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.host_info_loading {
                                    return;
                                }
                                this.refresh_host_info(cx);
                            })),
                    ),
            )
            .when(loading && snap.is_none(), |d| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(theme::TEXT_MUTED)
                        .child(if info_title == "Container" {
                            "Loading container info…"
                        } else {
                            "Loading host info…"
                        }),
                )
            })
            .when_some(err, |d, msg| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(theme::DANGER)
                        .child(msg),
                )
            })
            .when_some(snap, |d, s| {
                let is_docker = s.is_docker;
                let os_line = if s.kernel.is_empty() {
                    s.os.clone()
                } else {
                    format!("{} · {}", s.os, s.kernel)
                };
                let cpu_line = {
                    let model = if s.cpu_model.is_empty() {
                        "—".to_string()
                    } else {
                        s.cpu_model.clone()
                    };
                    if is_docker {
                        // Image identity only (no fake "0 cores").
                        model
                    } else if let Some(pct) = s.cpu_usage_pct {
                        format!("{model} · {} cores · {pct:.0}%", s.cpu_cores)
                    } else {
                        format!("{model} · {} cores", s.cpu_cores)
                    }
                };
                let footer = if is_docker {
                    match &s.load {
                        Some(name) if !name.is_empty() => format!("Name {name}"),
                        _ => String::new(),
                    }
                } else {
                    match &s.load {
                        Some(load) if !load.is_empty() => {
                            format!(
                                "Load {load} · Up {}",
                                host_info::format_uptime(s.uptime_secs)
                            )
                        }
                        _ => format!("Up {}", host_info::format_uptime(s.uptime_secs)),
                    }
                };
                let show_host_resources = !is_docker
                    && (s.mem_total > 0 || !s.disks.is_empty() || !s.gpus.is_empty());
                let show_docker_resources =
                    is_docker && (s.mem_total > 0 || s.cpu_usage_pct.is_some());
                let docker_ports = s.docker_ports.clone();
                let docker_volumes = s.docker_volumes.clone();
                let docker_networks = s.docker_networks.clone();
                let docker_env = s.docker_env.clone();
                let docker_command = s.docker_command.clone();
                let docker_workdir = s.docker_workdir.clone();
                let docker_user = s.docker_user.clone();
                let docker_status = s.docker_status.clone();
                let docker_restart = s.docker_restart_count;
                let docker_details_open = self.info_docker_details_open;
                let docker_has_details = !docker_env.is_empty()
                    || !docker_command.is_empty()
                    || !docker_workdir.is_empty()
                    || !docker_user.is_empty();
                let mem_used = s.mem_used;
                let mem_total = s.mem_total;
                let mem_ratio = s.mem_ratio();
                let cpu_usage_pct = s.cpu_usage_pct;
                let hostname = s.hostname.clone();
                let listening = s.listening;
                let disks = s.disks;
                let gpus = s.gpus;
                let footer_for_resources = footer.clone();
                let status_line = if is_docker {
                    let mut parts = Vec::new();
                    if !docker_status.is_empty() {
                        parts.push(docker_status.clone());
                    }
                    if s.uptime_secs > 0 {
                        parts.push(format!("up {}", host_info::format_uptime(s.uptime_secs)));
                    }
                    if docker_restart > 0 {
                        parts.push(format!("restarts {docker_restart}"));
                    }
                    if parts.is_empty() {
                        os_line.clone()
                    } else {
                        parts.join(" · ")
                    }
                } else {
                    os_line.clone()
                };

                // Build network / env copy cells outside map+cx closures (GPUI IntoElement borrow).
                let mut network_block = div().flex().flex_col().gap(px(2.0));
                let has_networks = !docker_networks.is_empty();
                for (i, n) in docker_networks.into_iter().enumerate() {
                    let label = if n.ip.is_empty() {
                        n.name.clone()
                    } else if n.name.is_empty() {
                        n.ip.clone()
                    } else {
                        format!("{} · {}", n.name, n.ip)
                    };
                    network_block = network_block.child(Self::info_copy_cell(
                        cx,
                        SharedString::from(format!("ctx-docker-net-{i}")),
                        label,
                        true,
                        false,
                    ));
                }
                let mut env_block = div().flex().flex_col().gap(px(2.0)).child(
                    div()
                        .text_xs()
                        .text_color(theme::TEXT_DISABLED)
                        .child("Env"),
                );
                let has_env = !docker_env.is_empty();
                for (i, line) in docker_env.into_iter().enumerate() {
                    env_block = env_block.child(Self::info_copy_cell(
                        cx,
                        SharedString::from(format!("ctx-docker-env-{i}")),
                        line,
                        true,
                        false,
                    ));
                }

                d.child(
                    // Identity: hostname as title, OS/CPU as muted lines.
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::TEXT)
                                .overflow_hidden()
                                .child(hostname),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme::TEXT_MUTED)
                                .overflow_hidden()
                                .child(status_line),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme::TEXT_MUTED)
                                .overflow_hidden()
                                .child(cpu_line),
                        )
                        .when(is_docker && has_networks, |d| d.child(network_block)),
                )
                .when(show_docker_resources, |d| {
                    d.child(
                        div()
                            .mt(px(theme::SPACE_1))
                            .pt(px(theme::SPACE_2))
                            .border_t_1()
                            .border_color(theme::BORDER_SUBTLE)
                            .flex()
                            .flex_col()
                            .gap(px(theme::SPACE_2))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::TEXT_MUTED)
                                    .child("Resources"),
                            )
                            .when_some(cpu_usage_pct, |d, pct| {
                                d.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme::TEXT_MUTED)
                                                .child("CPU"),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme::TEXT)
                                                .child(format!("{pct:.1}%")),
                                        ),
                                )
                            })
                            .when(mem_total > 0, |d| {
                                d.child(resource_meter(
                                    "Memory".into(),
                                    mem_used,
                                    mem_total,
                                    mem_ratio,
                                ))
                            }),
                    )
                })
                .when(show_host_resources, |d| {
                    d.child(
                    div()
                        .mt(px(theme::SPACE_1))
                        .pt(px(theme::SPACE_2))
                        .border_t_1()
                        .border_color(theme::BORDER_SUBTLE)
                        .flex()
                        .flex_col()
                        .gap(px(theme::SPACE_2))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::TEXT_MUTED)
                                .child("Resources"),
                        )
                        .child(resource_meter(
                            "Memory".into(),
                            mem_used,
                            mem_total,
                            mem_ratio,
                        ))
                        .children(disks.into_iter().map(|d| {
                            resource_meter(
                                format!("Disk ({})", d.mount),
                                d.used,
                                d.total,
                                d.ratio(),
                            )
                        }))
                        .children(gpus.into_iter().map(|g| {
                            // Name + optional VRAM meter (same pattern as Memory/Disk).
                            let detail = match (g.vram_used, g.vram_total, g.usage_pct) {
                                (Some(used), Some(total), Some(util)) => Some(format!(
                                    "{} / {} · util {util:.0}%",
                                    host_info::format_bytes(used),
                                    host_info::format_bytes(total)
                                )),
                                (Some(used), Some(total), None) => Some(format!(
                                    "{} / {}",
                                    host_info::format_bytes(used),
                                    host_info::format_bytes(total)
                                )),
                                (None, Some(total), Some(util)) => Some(format!(
                                    "{} total · util {util:.0}%",
                                    host_info::format_bytes(total)
                                )),
                                (None, Some(total), None) => {
                                    Some(format!("{} total", host_info::format_bytes(total)))
                                }
                                (None, None, Some(util)) => Some(format!("util {util:.0}%")),
                                _ => None,
                            };

                            if let (Some(_used), Some(_total), Some(ratio)) =
                                (g.vram_used, g.vram_total, g.vram_ratio())
                            {
                                let ratio = ratio.clamp(0.0, 1.0);
                                let pct = (ratio * 100.0) as u32;
                                let fill = if ratio >= 0.9 {
                                    theme::DANGER
                                } else {
                                    theme::ACCENT
                                };
                                let pct_color = if ratio >= 0.9 {
                                    theme::DANGER
                                } else {
                                    theme::TEXT
                                };
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::TEXT)
                                            .overflow_hidden()
                                            .child(g.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(theme::SPACE_1))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme::TEXT_MUTED)
                                                    .child("VRAM"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(pct_color)
                                                    .child(format!("{pct}%")),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .h(px(6.0))
                                            .rounded(px(3.0))
                                            .bg(theme::BORDER_SUBTLE)
                                            .overflow_hidden()
                                            .child(
                                                div()
                                                    .h_full()
                                                    .rounded(px(3.0))
                                                    .bg(fill)
                                                    .w(relative(ratio)),
                                            ),
                                    )
                                    .when_some(detail, |d, text| {
                                        d.child(
                                            div()
                                                .text_xs()
                                                .text_color(theme::TEXT_MUTED)
                                                .child(text),
                                        )
                                    })
                            } else {
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(theme::SPACE_1))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme::TEXT_MUTED)
                                                    .child("GPU"),
                                            )
                                            .when_some(g.usage_pct, |d, util| {
                                                d.child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(theme::TEXT)
                                                        .child(format!("{util:.0}%")),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::TEXT)
                                            .overflow_hidden()
                                            .child(g.name),
                                    )
                                    .when_some(detail.filter(|_| g.vram_total.is_some()), |d, text| {
                                        d.child(
                                            div()
                                                .text_xs()
                                                .text_color(theme::TEXT_MUTED)
                                                .child(text),
                                        )
                                    })
                            }
                        }))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme::TEXT_MUTED)
                                .child(footer_for_resources),
                        ),
                )
                })
                .when(is_docker && !footer.is_empty(), |d| {
                    d.child(
                        div()
                            .mt(px(theme::SPACE_1))
                            .text_xs()
                            .text_color(theme::TEXT_MUTED)
                            .child(footer),
                    )
                })
                .when(is_docker, |d| {
                    d.child(
                        div()
                            .mt(px(theme::SPACE_1))
                            .pt(px(theme::SPACE_2))
                            .border_t_1()
                            .border_color(theme::BORDER_SUBTLE)
                            .flex()
                            .flex_col()
                            .gap(px(theme::SPACE_1))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::TEXT_MUTED)
                                    .child("Ports"),
                            )
                            .when(docker_ports.is_empty(), |d| {
                                d.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::TEXT_DISABLED)
                                        .child("No published ports"),
                                )
                            })
                            .children(docker_ports.into_iter().enumerate().map(|(i, row)| {
                                let left = if row.host.is_empty() {
                                    "—".to_string()
                                } else {
                                    row.host
                                };
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(theme::SPACE_2))
                                    .child(Self::info_copy_cell(
                                        cx,
                                        SharedString::from(format!("ctx-docker-port-host-{i}")),
                                        left,
                                        false,
                                        false,
                                    ))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::TEXT_MUTED)
                                            .child("→"),
                                    )
                                    .child(Self::info_copy_cell(
                                        cx,
                                        SharedString::from(format!("ctx-docker-port-ctn-{i}")),
                                        row.container,
                                        true,
                                        true,
                                    ))
                            })),
                    )
                    .child(
                        div()
                            .mt(px(theme::SPACE_1))
                            .pt(px(theme::SPACE_2))
                            .border_t_1()
                            .border_color(theme::BORDER_SUBTLE)
                            .flex()
                            .flex_col()
                            .gap(px(theme::SPACE_1))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::TEXT_MUTED)
                                    .child("Volumes"),
                            )
                            .when(docker_volumes.is_empty(), |d| {
                                d.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::TEXT_DISABLED)
                                        .child("No mounts"),
                                )
                            })
                            .when(!docker_volumes.is_empty(), |d| {
                                d.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(theme::SPACE_2))
                                        .child(
                                            div()
                                                .w(px(52.0))
                                                .text_xs()
                                                .text_color(theme::TEXT_DISABLED)
                                                .child("Type"),
                                        )
                                        .child(
                                            div()
                                                .w(px(40.0))
                                                .text_xs()
                                                .text_color(theme::TEXT_DISABLED)
                                                .whitespace_nowrap()
                                                .child("Mode"),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(theme::TEXT_DISABLED)
                                                .child("Source"),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(theme::TEXT_DISABLED)
                                                .child("Destination"),
                                        ),
                                )
                            })
                            .children(docker_volumes.into_iter().enumerate().map(|(i, row)| {
                                let src = if row.source.is_empty() {
                                    "—".to_string()
                                } else {
                                    row.source
                                };
                                let dest = if row.destination.is_empty() {
                                    "—".to_string()
                                } else {
                                    row.destination
                                };
                                let mode = if row.read_only { "ro" } else { "rw" };
                                let kind = row.kind;
                                div()
                                    .flex()
                                    .items_start()
                                    .gap(px(theme::SPACE_2))
                                    .child(
                                        div()
                                            .w(px(52.0))
                                            .text_xs()
                                            .text_color(theme::TEXT_MUTED)
                                            .overflow_hidden()
                                            .child(kind),
                                    )
                                    .child(
                                        div()
                                            .w(px(40.0))
                                            .text_xs()
                                            .font_family("Consolas")
                                            .text_color(theme::TEXT_MUTED)
                                            .whitespace_nowrap()
                                            .child(mode),
                                    )
                                    .child(Self::info_copy_cell(
                                        cx,
                                        SharedString::from(format!("ctx-docker-vol-src-{i}")),
                                        src,
                                        false,
                                        true,
                                    ))
                                    .child(Self::info_copy_cell(
                                        cx,
                                        SharedString::from(format!("ctx-docker-vol-dst-{i}")),
                                        dest,
                                        true,
                                        true,
                                    ))
                            })),
                    )
                })
                .when(is_docker && docker_has_details, |d| {
                    d.child(
                        div()
                            .mt(px(theme::SPACE_1))
                            .pt(px(theme::SPACE_2))
                            .border_t_1()
                            .border_color(theme::BORDER_SUBTLE)
                            .flex()
                            .flex_col()
                            .gap(px(theme::SPACE_1))
                            .child(
                                div()
                                    .id("ctx-docker-details-toggle")
                                    .flex()
                                    .items_center()
                                    .gap(px(theme::SPACE_1))
                                    .cursor_pointer()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::TEXT_MUTED)
                                            .child(if docker_details_open { "▾" } else { "▸" }),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme::TEXT_MUTED)
                                            .child("Details"),
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.info_docker_details_open =
                                            !this.info_docker_details_open;
                                        cx.notify();
                                    })),
                            )
                            .when(docker_details_open, |d| {
                                d.when(!docker_user.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .flex()
                                            .gap(px(theme::SPACE_2))
                                            .child(
                                                div()
                                                    .w(px(56.0))
                                                    .text_xs()
                                                    .text_color(theme::TEXT_DISABLED)
                                                    .child("User"),
                                            )
                                            .child(Self::info_copy_cell(
                                                cx,
                                                "ctx-docker-user".into(),
                                                docker_user,
                                                false,
                                                true,
                                            )),
                                    )
                                })
                                .when(!docker_workdir.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .flex()
                                            .gap(px(theme::SPACE_2))
                                            .child(
                                                div()
                                                    .w(px(56.0))
                                                    .text_xs()
                                                    .text_color(theme::TEXT_DISABLED)
                                                    .child("Workdir"),
                                            )
                                            .child(Self::info_copy_cell(
                                                cx,
                                                "ctx-docker-workdir".into(),
                                                docker_workdir,
                                                false,
                                                true,
                                            )),
                                    )
                                })
                                .when(!docker_command.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.0))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme::TEXT_DISABLED)
                                                    .child("Command"),
                                            )
                                            .child(Self::info_copy_cell(
                                                cx,
                                                "ctx-docker-cmd".into(),
                                                docker_command,
                                                false,
                                                false,
                                            )),
                                    )
                                })
                                .when(has_env, |d| d.child(env_block))
                            }),
                    )
                })
                .when(!listening.is_empty(), |d| {
                    d.child(
                        div()
                            .mt(px(theme::SPACE_1))
                            .pt(px(theme::SPACE_2))
                            .border_t_1()
                            .border_color(theme::BORDER_SUBTLE)
                            .flex()
                            .flex_col()
                            .gap(px(theme::SPACE_1))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::TEXT_MUTED)
                                    .child("Listening"),
                            )
                            .children(listening.into_iter().map(|row| {
                                let label = if row.proto == "udp" {
                                    format!("{} · udp", row.port)
                                } else {
                                    row.port.to_string()
                                };
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(theme::SPACE_2))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_family("Consolas")
                                            .text_color(theme::TEXT)
                                            .child(label),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .text_color(theme::TEXT_MUTED)
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .child(row.process),
                                    )
                            })),
                    )
                })
            })
            .child(self.render_port_forwards(cx))
            .into_any_element()
    }

    fn focused_forwards(
        &self,
        cx: &App,
    ) -> Option<(Uuid, crate::session::forward::ForwardHandle, ConnectionState)> {
        let tab = self.tabs.read(cx).active_tab()?;
        let pane = tab.focused_pane()?;
        let fwd = pane.ssh_forwards.clone()?;
        Some((pane.id, fwd, pane.state))
    }

    fn render_port_forwards(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::session::forward::ForwardStatus;

        let focused = self.focused_forwards(cx);
        let (state, snap) = match &focused {
            Some((_, handle, state)) => (*state, Some(handle.snapshot())),
            None => (ConnectionState::Idle, None),
        };
        let is_ssh = self
            .tabs
            .read(cx)
            .active_tab()
            .and_then(|t| t.focused_pane())
            .is_some_and(|p| !p.kind.is_local());
        let connecting = matches!(state, ConnectionState::Connecting);
        let connected = matches!(state, ConnectionState::Connected);
        let copy_all_flash = self.fwd_copy_flash == Some(FwdCopyFlash::All);

        div()
            .flex()
            .flex_col()
            .gap(px(theme::SPACE_1))
            .mt(px(theme::SPACE_2))
            .pt(px(theme::SPACE_2))
            .border_t_1()
            .border_color(theme::BORDER_SUBTLE)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::TEXT_MUTED)
                            .child("Port forwarding"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(theme::SPACE_1))
                            .when(
                                connected
                                    && snap.as_ref().is_some_and(|s| !s.rows.is_empty()),
                                |d| {
                                    d.child(
                                        div()
                                            .id("ctx-fwd-copy-all")
                                            .px(px(theme::SPACE_2))
                                            .py(px(2.0))
                                            .rounded(px(theme::RADIUS_SM))
                                            .text_xs()
                                            .text_color(if copy_all_flash {
                                                theme::SUCCESS
                                            } else {
                                                theme::TEXT_MUTED
                                            })
                                            .cursor_pointer()
                                            .hover(|s| {
                                                s.bg(theme::HOVER).text_color(theme::TEXT)
                                            })
                                            .child(if copy_all_flash {
                                                "Copied"
                                            } else {
                                                "Copy ssh"
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.copy_open_ssh_forwards(None, cx);
                                            })),
                                    )
                                },
                            )
                            .when(connected && focused.is_some(), |d| {
                                d.child(
                                    div()
                                        .id("ctx-fwd-temp")
                                        .px(px(theme::SPACE_2))
                                        .py(px(2.0))
                                        .rounded(px(theme::RADIUS_SM))
                                        .text_xs()
                                        .text_color(theme::TEXT_MUTED)
                                        .cursor_pointer()
                                        .hover(|s| {
                                            s.bg(theme::HOVER).text_color(theme::TEXT)
                                        })
                                        .child("+ Temporary")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.begin_temporary_forward(cx);
                                        })),
                                )
                            }),
                    ),
            )
            .when(
                snap.as_ref().is_some_and(|s| s.forwarding_denied),
                |d| {
                    d.child(
                        div()
                            .text_xs()
                            .text_color(theme::DANGER)
                            .child(
                                "Server disabled TCP forwarding (AllowTcpForwarding)",
                            ),
                    )
                },
            )
            .when(!is_ssh, |d| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(theme::TEXT_DISABLED)
                        .child("SSH sessions only"),
                )
            })
            .when(is_ssh && connecting, |d| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(theme::TEXT_MUTED)
                        .child("Waiting for connection…"),
                )
            })
            .when(is_ssh && !connecting && !connected, |d| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(theme::TEXT_MUTED)
                        .child("Connect to enable forwards"),
                )
            })
            .when_some(snap.filter(|_| connected), |d, snap| {
                if snap.rows.is_empty() {
                    d.child(
                        div()
                            .text_xs()
                            .text_color(theme::TEXT_DISABLED)
                            .child("No active forwards"),
                    )
                } else {
                    d.children(snap.rows.into_iter().map(|row| {
                        let id = row.id;
                        let status_color = match &row.status {
                            ForwardStatus::Listening => theme::SUCCESS,
                            ForwardStatus::Error(_) => theme::DANGER,
                            ForwardStatus::Starting => theme::TEXT_MUTED,
                            ForwardStatus::Stopped => theme::TEXT_DISABLED,
                        };
                        let status_text = row.status.label().to_string();
                        let title = if row.name.trim().is_empty() {
                            format!(
                                "{}:{} → {}:{}",
                                row.bind_host, row.bind_port, row.target_host, row.target_port
                            )
                        } else {
                            format!(
                                "{}  {}:{} → {}:{}",
                                row.name,
                                row.bind_host,
                                row.bind_port,
                                row.target_host,
                                row.target_port
                            )
                        };
                        let dial = row.last_dial_error.clone();
                        let listening = row.status.is_listening();
                        let is_err = row.status.is_error();
                        let copied = self.fwd_copy_flash == Some(FwdCopyFlash::Rule(id));
                        div()
                            .id(SharedString::from(format!("ctx-fwd-{id}")))
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .px(px(theme::SPACE_1))
                            .py(px(theme::SPACE_1))
                            .rounded(px(theme::RADIUS_SM))
                            .hover(|s| s.bg(theme::HOVER))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(theme::SPACE_1))
                                    .child(
                                        div()
                                            .size(px(7.0))
                                            .rounded_full()
                                            .bg(status_color)
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .text_color(theme::TEXT)
                                            .overflow_hidden()
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(status_color)
                                            .child(status_text),
                                    )
                                    .when(listening, |d| {
                                        d.child(
                                            div()
                                                .id(SharedString::from(format!("ctx-fwd-stop-{id}")))
                                                .text_xs()
                                                .text_color(theme::TEXT_MUTED)
                                                .cursor_pointer()
                                                .child("Stop")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.stop_forward(id, cx);
                                                })),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("ctx-fwd-copy-{id}")))
                                            .text_xs()
                                            .text_color(if copied {
                                                theme::SUCCESS
                                            } else {
                                                theme::TEXT_MUTED
                                            })
                                            .cursor_pointer()
                                            .child(if copied { "Copied" } else { "Copy" })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.copy_open_ssh_forwards(Some(id), cx);
                                            })),
                                    )
                                    .when(is_err, |d| {
                                        d.child(
                                            div()
                                                .id(SharedString::from(format!("ctx-fwd-retry-{id}")))
                                                .text_xs()
                                                .text_color(theme::TEXT_MUTED)
                                                .cursor_pointer()
                                                .child("Retry")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.retry_forward(id, cx);
                                                })),
                                        )
                                    }),
                            )
                            .when_some(dial, |d, msg| {
                                d.child(
                                    div()
                                        .pl(px(14.0))
                                        .text_xs()
                                        .text_color(theme::DANGER)
                                        .child(msg),
                                )
                            })
                    }))
                }
            })
            .when_some(self.forward_temp.as_ref(), |d, edit| {
                d.child(self.render_temp_forward_form(edit, cx))
            })
    }

    fn begin_temporary_forward(&mut self, cx: &mut Context<Self>) {
        let avoid: Vec<u16> = self
            .focused_forwards(cx)
            .map(|(_, handle, _)| {
                handle
                    .snapshot()
                    .rows
                    .into_iter()
                    .map(|r| r.bind_port)
                    .collect()
            })
            .unwrap_or_default();
        let suggested = suggest_free_bind_port("127.0.0.1", &avoid);
        let (bind_port, focus) = match suggested {
            Some(p) => (RenameEdit::new(p.to_string()), TempForwardField::TargetPort),
            None => (RenameEdit::new(""), TempForwardField::BindPort),
        };
        self.forward_temp = Some(ForwardTempEdit {
            bind_port,
            target_host: RenameEdit::new("127.0.0.1"),
            target_port: RenameEdit::new(""),
            name: RenameEdit::new(""),
            focus,
        });
        self.start_prompt_caret_blink(cx);
        cx.notify();
    }

    fn submit_temporary_forward(&mut self, cx: &mut Context<Self>) {
        let Some(edit) = self.forward_temp.as_ref() else {
            return;
        };
        let bind_port: u16 = match edit.bind_port.text.trim().parse() {
            Ok(0) | Err(_) => {
                self.host_info_error = Some("Listen port must be 1–65535".into());
                cx.notify();
                return;
            }
            Ok(p) => p,
        };
        let target_port: u16 = match edit.target_port.text.trim().parse() {
            Ok(0) | Err(_) => {
                self.host_info_error = Some("Target port must be 1–65535".into());
                cx.notify();
                return;
            }
            Ok(p) => p,
        };
        let target_host = {
            let h = edit.target_host.text.trim();
            if h.is_empty() {
                self.host_info_error = Some("Target host is required".into());
                cx.notify();
                return;
            }
            h.to_string()
        };
        let mut rule = crate::model::PortForwardRule::new_local(bind_port, target_host, target_port);
        rule.name = edit.name.text.trim().to_string();
        let Some((_, handle, _)) = self.focused_forwards(cx) else {
            self.host_info_error = Some("No SSH session".into());
            cx.notify();
            return;
        };
        match handle.start(rule, true) {
            Ok(()) => {
                self.forward_temp = None;
                self.host_info_error = None;
                cx.emit(ContextPanelEvent::Toast("Temporary forward started".into()));
            }
            Err(err) => {
                self.host_info_error = Some(format!("{err:#}"));
            }
        }
        cx.notify();
    }

    fn stop_forward(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if let Some((_, handle, _)) = self.focused_forwards(cx) {
            if let Err(err) = handle.stop(id) {
                self.host_info_error = Some(format!("{err:#}"));
            }
        }
        cx.notify();
    }

    /// Copy `ssh -L … user@host` for one forward (`Some(id)`) or all runtime rows (`None`).
    fn copy_open_ssh_forwards(&mut self, only_id: Option<Uuid>, cx: &mut Context<Self>) {
        let Some((user, host, port, identity)) = self.focused_ssh_open_ssh_target(cx) else {
            cx.emit(ContextPanelEvent::Toast("No SSH connection details".into()));
            return;
        };
        let Some((_, handle, _)) = self.focused_forwards(cx) else {
            cx.emit(ContextPanelEvent::Toast("No forwards".into()));
            return;
        };
        let snap = handle.snapshot();
        let flags: Vec<String> = snap
            .rows
            .iter()
            .filter(|r| only_id.is_none_or(|id| r.id == id))
            .map(|r| r.open_ssh_flag())
            .collect();
        if flags.is_empty() {
            cx.emit(ContextPanelEvent::Toast("No forwards to copy".into()));
            return;
        }
        let jump = self.focused_ssh_jump(cx);
        let cmd = format_open_ssh_command(
            &user,
            &host,
            port,
            identity.as_deref(),
            &flags,
            jump.as_ref().map(|(u, h, p)| (u.as_str(), h.as_str(), *p)),
        );
        cx.write_to_clipboard(ClipboardItem::new_string(cmd));
        let flash = match only_id {
            Some(id) => FwdCopyFlash::Rule(id),
            None => FwdCopyFlash::All,
        };
        self.fwd_copy_flash = Some(flash);
        self._fwd_copy_flash_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(1500))
                .await;
            this.update(cx, |this, cx| {
                this.fwd_copy_flash = None;
                this._fwd_copy_flash_task = None;
                cx.notify();
            })
            .ok();
        }));
        cx.emit(ContextPanelEvent::Toast("Copied ssh command".into()));
        cx.notify();
    }

    fn focused_ssh_open_ssh_target(
        &self,
        cx: &App,
    ) -> Option<(String, String, u16, Option<PathBuf>)> {
        let pane = self.tabs.read(cx).active_tab()?.focused_pane()?;
        // Prefer live pane kind (covers ephemeral / unsaved sessions).
        match &pane.kind {
            ProfileKind::Ssh {
                host,
                port,
                user,
                auth,
                ..
            } => {
                let identity = match auth {
                    SshAuth::PrivateKey { path } => Some(path.clone()),
                    SshAuth::Password { .. } => None,
                };
                Some((user.clone(), host.clone(), *port, identity))
            }
            ProfileKind::Local { .. } => None,
        }
    }

    fn focused_ssh_jump(&self, cx: &App) -> Option<(String, String, u16)> {
        let pane = self.tabs.read(cx).active_tab()?.focused_pane()?;
        let j = pane.kind.ssh_jump()?;
        Some((j.user.clone(), j.host.clone(), j.port))
    }

    fn retry_forward(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if let Some((_, handle, _)) = self.focused_forwards(cx) {
            if let Err(err) = handle.retry(id) {
                self.host_info_error = Some(format!("{err:#}"));
            }
        }
        cx.notify();
    }

    fn render_temp_forward_form(
        &self,
        edit: &ForwardTempEdit,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(theme::SPACE_1))
            .p(px(theme::SPACE_2))
            .rounded(px(theme::RADIUS_SM))
            .border_1()
            .border_color(theme::BORDER_SUBTLE)
            .bg(theme::BG)
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::TEXT)
                    .child("Temporary Local forward"),
            )
            .child(
                div()
                    .flex()
                    .gap(px(theme::SPACE_1))
                    .child(
                        div()
                            .w(px(72.0))
                            .child(self.temp_fwd_field("Listen", &edit.bind_port, TempForwardField::BindPort, cx)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(self.temp_fwd_field("Target host", &edit.target_host, TempForwardField::TargetHost, cx)),
                    )
                    .child(
                        div()
                            .w(px(72.0))
                            .child(self.temp_fwd_field("Port", &edit.target_port, TempForwardField::TargetPort, cx)),
                    ),
            )
            .child(self.temp_fwd_field("Name (optional)", &edit.name, TempForwardField::Name, cx))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(theme::SPACE_1))
                    .child(
                        div()
                            .id("ctx-fwd-temp-cancel")
                            .px(px(theme::SPACE_2))
                            .py(px(2.0))
                            .text_xs()
                            .text_color(theme::TEXT_MUTED)
                            .cursor_pointer()
                            .child("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.forward_temp = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("ctx-fwd-temp-start")
                            .px(px(theme::SPACE_2))
                            .py(px(2.0))
                            .rounded(px(theme::RADIUS_SM))
                            .bg(theme::HOVER)
                            .text_xs()
                            .text_color(theme::TEXT)
                            .cursor_pointer()
                            .child("Start")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.submit_temporary_forward(cx);
                            })),
                    ),
            )
    }

    fn temp_fwd_field(
        &self,
        label: &'static str,
        edit: &RenameEdit,
        field: TempForwardField,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = self
            .forward_temp
            .as_ref()
            .is_some_and(|e| e.focus == field);
        div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(
                div()
                    .text_xs()
                    .text_color(theme::TEXT_MUTED)
                    .child(label),
            )
            .child(
                div()
                    .id(SharedString::from(format!("ctx-fwd-temp-{label}")))
                    .px(px(theme::SPACE_2))
                    .py(px(theme::SPACE_1))
                    .rounded(px(theme::RADIUS_SM))
                    .bg(theme::ELEVATED)
                    .border_1()
                    .border_color(if active {
                        theme::ACCENT
                    } else {
                        theme::BORDER_SUBTLE
                    })
                    .cursor_text()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            if let Some(e) = this.forward_temp.as_mut() {
                                e.focus = field;
                            }
                            this.focus_handle.focus(window);
                            cx.notify();
                            cx.stop_propagation();
                        }),
                    )
                    .child(if active {
                        edit.into_element_bare()
                    } else {
                        div()
                            .text_xs()
                            .text_color(if edit.text.is_empty() {
                                theme::TEXT_DISABLED
                            } else {
                                theme::TEXT
                            })
                            .child(if edit.text.is_empty() {
                                "…".to_string()
                            } else {
                                edit.text.clone()
                            })
                            .into_any_element()
                    }),
            )
    }
}

/// Spawn one transfer job: own SSH connection, per-host concurrency slot, then close.
///
/// `reply` receives exactly one outcome; progress arrives on the bounded `progress` channel.
fn spawn_transfer_job(
    target: TransferTarget,
    job: TransferJob,
    progress: flume::Sender<TransferProgress>,
    cancel: TransferCancel,
    reply: flume::Sender<anyhow::Result<crate::session::sftp::TransferOutcome>>,
) {
    crate::session::sftp::spawn_transfer(target, job, progress, cancel, reply);
}

fn default_local_home() -> String {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(|p| PathBuf::from(p).to_string_lossy().into_owned())
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "C:\\".into()
            } else {
                "/".into()
            }
        })
}

#[derive(Clone, Copy)]
struct DetailsColumns {
    mtime: bool,
    kind: bool,
    ext: bool,
}

fn details_columns(panel_width: f32) -> DetailsColumns {
    // Context panel width: name+size always; then mtime; then type; then ext.
    DetailsColumns {
        mtime: panel_width >= 300.0,
        kind: panel_width >= 400.0,
        ext: panel_width >= 520.0,
    }
}

fn column_width(field: SortField) -> f32 {
    match field {
        SortField::Name => 0.0,
        SortField::Mtime => 118.0,
        SortField::Kind => 56.0,
        SortField::Ext => 44.0,
        SortField::Size => 56.0,
    }
}

/// Temp path for download-then-open: `%TEMP%/Loom/open/<uuid>/<safe-name>`.
fn open_cache_path(name: &str) -> std::io::Result<PathBuf> {
    let safe = name
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == '\0' || c == ':' {
                '_'
            } else {
                c
            }
        })
        .collect::<String>();
    let safe = if safe.is_empty() {
        "download".into()
    } else {
        safe
    };
    let dir = std::env::temp_dir()
        .join("Loom")
        .join("open")
        .join(Uuid::new_v4().to_string());
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(safe))
}

fn entry_extension(name: &str) -> String {
    Path::new(name)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
        .unwrap_or_default()
}

fn entry_kind_label(entry: &RemoteEntry) -> &'static str {
    if entry.is_dir { "Folder" } else { "File" }
}

fn cmp_entries(a: &RemoteEntry, b: &RemoteEntry, field: SortField, asc: bool) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let by_name = || a.name.to_lowercase().cmp(&b.name.to_lowercase());
    let dirs_first = || match (a.is_dir, b.is_dir) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => Ordering::Equal,
    };
    match field {
        SortField::Name => {
            let name_ord = if asc {
                by_name()
            } else {
                by_name().reverse()
            };
            dirs_first().then(name_ord)
        }
        SortField::Kind => {
            let kind_ord = a.is_dir.cmp(&b.is_dir).reverse();
            let kind_ord = if asc { kind_ord } else { kind_ord.reverse() };
            kind_ord.then_with(by_name)
        }
        SortField::Size => {
            let size_ord = if asc {
                a.size.cmp(&b.size)
            } else {
                a.size.cmp(&b.size).reverse()
            };
            size_ord.then_with(by_name)
        }
        SortField::Mtime => {
            let ta = a.mtime.unwrap_or(0);
            let tb = b.mtime.unwrap_or(0);
            let time_ord = if asc { ta.cmp(&tb) } else { ta.cmp(&tb).reverse() };
            time_ord.then_with(by_name)
        }
        SortField::Ext => {
            let ext_ord = entry_extension(&a.name).cmp(&entry_extension(&b.name));
            let ext_ord = if asc { ext_ord } else { ext_ord.reverse() };
            dirs_first().then(ext_ord).then_with(by_name)
        }
    }
}

fn format_mtime(secs: Option<u64>) -> String {
    let Some(secs) = secs else {
        return String::new();
    };
    use chrono::{DateTime, Local};
    let Some(dt) = DateTime::from_timestamp(secs as i64, 0) else {
        return String::new();
    };
    dt.with_timezone(&Local).format("%Y/%m/%d %H:%M").to_string()
}

fn chars_eq_ci(a: char, b: char) -> bool {
    if a.eq_ignore_ascii_case(&b) {
        return true;
    }
    a.to_lowercase().eq(b.to_lowercase())
}

/// Non-overlapping case-insensitive substring ranges as Unicode scalar indices.
fn match_ranges(name: &str, query: &str) -> Vec<(usize, usize)> {
    let name_chars: Vec<char> = name.chars().collect();
    let query_chars: Vec<char> = query.chars().collect();
    let qlen = query_chars.len();
    if qlen == 0 || name_chars.len() < qlen {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i + qlen <= name_chars.len() {
        let matched = name_chars[i..i + qlen]
            .iter()
            .zip(query_chars.iter())
            .all(|(a, b)| chars_eq_ci(*a, *b));
        if matched {
            out.push((i, i + qlen));
            i += qlen;
        } else {
            i += 1;
        }
    }
    out
}

fn name_matches(name: &str, query: &str) -> bool {
    let q = query.trim();
    if q.is_empty() {
        return true;
    }
    !match_ranges(name, q).is_empty()
}

fn highlighted_entry_name(name: &str, query: &str) -> AnyElement {
    let q = query.trim();
    let base = div()
        .flex()
        .items_center()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .text_xs()
        .text_color(theme::TEXT);

    if q.is_empty() {
        return base.child(name.to_string()).into_any_element();
    }

    let ranges = match_ranges(name, q);
    if ranges.is_empty() {
        return base.child(name.to_string()).into_any_element();
    }

    let chars: Vec<char> = name.chars().collect();
    let mut row = base;
    let mut i = 0usize;
    for (start, end) in ranges {
        if i < start {
            let plain: String = chars[i..start].iter().collect();
            row = row.child(div().whitespace_nowrap().child(plain));
        }
        let hit: String = chars[start..end].iter().collect();
        row = row.child(
            div()
                .whitespace_nowrap()
                .rounded(px(2.0))
                .bg(theme::ACCENT.opacity(0.4))
                .font_weight(FontWeight::SEMIBOLD)
                .child(hit),
        );
        i = end;
    }
    if i < chars.len() {
        let rest: String = chars[i..].iter().collect();
        row = row.child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .child(rest),
        );
    }
    row.into_any_element()
}

fn format_size(n: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let n = n as f64;
    if n >= GB {
        format!("{:.1} GB", n / GB)
    } else if n >= MB {
        format!("{:.1} MB", n / MB)
    } else if n >= KB {
        format!("{:.0} KB", n / KB)
    } else {
        format!("{n:.0} B")
    }
}

fn format_duration(d: std::time::Duration) -> String {
    let secs = d.as_secs_f64();
    if secs < 10.0 {
        format!("{secs:.1}s")
    } else if secs < 60.0 {
        format!("{:.0}s", secs)
    } else if secs < 3600.0 {
        let m = (secs / 60.0).floor() as u32;
        let s = (secs % 60.0).floor() as u32;
        format!("{m}m{s:02}s")
    } else {
        let h = (secs / 3600.0).floor() as u32;
        let m = ((secs % 3600.0) / 60.0).floor() as u32;
        format!("{h}h{m:02}m")
    }
}

fn transfer_elapsed(row: &TransferRow) -> Option<std::time::Duration> {
    row.elapsed.or_else(|| row.started_at.map(|t| t.elapsed()))
}

fn format_rate(bytes_per_sec: f64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    if bytes_per_sec >= MB {
        format!("{:.1} MB/s", bytes_per_sec / MB)
    } else if bytes_per_sec >= KB {
        format!("{:.0} KB/s", bytes_per_sec / KB)
    } else if bytes_per_sec > 0.0 {
        format!("{:.0} B/s", bytes_per_sec)
    } else {
        String::new()
    }
}

fn transfer_status_label(row: &TransferRow) -> String {
    let mut parts: Vec<String> = Vec::new();

    // Folder jobs first walk the tree (files_done stays 0, bytes_done stays 0 while
    // files_total / bytes_total grow). Queued means the transfer lane has not started yet.
    let scanning = row.is_dir
        && row.bytes_done == 0
        && matches!(
            &row.status,
            TransferStatus::Running {
                files_done: Some(0) | None,
                ..
            }
        );

    match &row.status {
        TransferStatus::Queued => {
            parts.push("Queued".into());
        }
        TransferStatus::Running {
            done,
            total,
            files_done,
            files_total,
        } => {
            if let Some(phase) = row.phase.as_ref().filter(|s| !s.is_empty()) {
                parts.push(phase.clone());
            }
            if scanning {
                parts.push(match files_total {
                    Some(t) => format!("Scanning · {t}"),
                    None => "Scanning…".into(),
                });
            } else if row.is_dir || files_total.is_some() || files_done.is_some() {
                let d = files_done.unwrap_or(0);
                parts.push(match files_total {
                    Some(t) => format!("{d}/{t}"),
                    None => {
                        if row.phase.is_some() {
                            String::new()
                        } else {
                            "…".into()
                        }
                    }
                });
            } else {
                match total {
                    Some(t) if *t > 0 => {
                        parts.push(format!("{}%", ((*done as f64 / *t as f64) * 100.0) as u32));
                    }
                    _ if *done > 0 => {
                        parts.push(format_size(*done));
                    }
                    _ if row.phase.is_none() => {
                        parts.push("…".into());
                    }
                    _ => {}
                }
            }
            parts.retain(|p| !p.is_empty());
        }
        TransferStatus::Done { files } => {
            parts.push("Done".into());
            if let Some(n) = files {
                parts.push(format!("{n}/{n}"));
            }
        }
        TransferStatus::Failed(msg) => {
            let lower = msg.to_ascii_lowercase();
            if lower.contains("cancelled") || lower.contains("canceled") {
                parts.push("Cancelled".into());
            } else {
                // Badge stays short; the row body shows the raw error as-is.
                parts.push("Failed".into());
            }
        }
    }

    // Queued: optional known size only (no rate / elapsed — not running yet).
    if matches!(&row.status, TransferStatus::Queued) {
        if let Some(total) = row.bytes_total.filter(|t| *t > 0) {
            parts.push(format_size(total));
        }
        return parts.join(" · ");
    }

    let size_label = match (row.bytes_done, row.bytes_total, scanning) {
        (done, Some(total), false) if total > 0 && done > 0 && done < total => {
            Some(format!("{} / {}", format_size(done), format_size(total)))
        }
        (_, Some(total), true) if total > 0 => Some(format_size(total)),
        (done, Some(total), false) if total > 0 && done >= total => Some(format_size(total)),
        (_, Some(total), false) if total > 0 && row.bytes_done == 0 => Some(format_size(total)),
        (done, None, false) if done > 0 => Some(format_size(done)),
        _ => None,
    };
    if let Some(s) = size_label {
        // Avoid duplicating size when Running already pushed format_size(done) above.
        if !parts.iter().any(|p| p == &s) {
            parts.push(s);
        }
    }

    // Live average rate while bytes are moving (not during folder scan).
    if !scanning
        && matches!(&row.status, TransferStatus::Running { .. })
        && row.bytes_done > 0
    {
        if let Some(started) = row.started_at {
            let secs = started.elapsed().as_secs_f64().max(0.001);
            let rate = format_rate(row.bytes_done as f64 / secs);
            if !rate.is_empty() {
                parts.push(rate);
            }
        }
    }

    if let Some(d) = transfer_elapsed(row) {
        if matches!(
            &row.status,
            TransferStatus::Running { .. } | TransferStatus::Done { .. }
        ) || (matches!(&row.status, TransferStatus::Failed(_)) && row.started_at.is_some())
        {
            parts.push(format_duration(d));
        }
    }

    if parts.is_empty() {
        "…".into()
    } else {
        parts.join(" · ")
    }
}

impl Focusable for ContextPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Filter field uses `text_xs`; approximate glyph width for mouse hit-test.
const FILTER_CHAR_W: f32 = 6.5;

fn filter_edit(text: impl Into<String>) -> RenameEdit {
    let mut edit = RenameEdit::new(text);
    edit.move_end(false);
    edit
}

impl Render for ContextPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Keep Files browser in sync when the focused pane changes.
        self.sync_session(cx);
        let transfer_menu = self.render_transfer_menu(cx);
        let entry_menu = self.render_entry_menu(cx);
        let path_bar_menu = self.render_path_bar_menu(cx);

        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme::SIDEBAR_BG)
            .border_l_1()
            .border_color(theme::BORDER)
            .track_focus(&self.focus_handle)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    let mut changed = false;
                    if this.transfer_menu.is_some() {
                        this.transfer_menu = None;
                        changed = true;
                    }
                    if this.entry_menu.is_some() {
                        this.entry_menu = None;
                        changed = true;
                    }
                    if this.path_bar_menu.is_some() {
                        this.path_bar_menu = None;
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if this.handle_prompt_key(event, cx) {
                    cx.stop_propagation();
                    return;
                }
                if this.handle_path_key(event, cx) {
                    cx.stop_propagation();
                    return;
                }
                if this.handle_search_key(event, cx) {
                    cx.stop_propagation();
                    return;
                }
                if event.keystroke.key.as_str() != "escape" {
                    return;
                }
                if this.transfer_menu.is_some()
                    || this.entry_menu.is_some()
                    || this.path_bar_menu.is_some()
                {
                    this.transfer_menu = None;
                    this.entry_menu = None;
                    this.path_bar_menu = None;
                    cx.notify();
                    cx.stop_propagation();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.files_sash_drag {
                        this.files_sash_drag = false;
                        let ratio = this.list_ratio.clamp(0.35, 0.9);
                        this.list_ratio = ratio;
                        this.store.update(cx, |s, _| {
                            s.ui_state.context_files_list_ratio = ratio;
                            s.persist_now();
                        });
                        cx.notify();
                        return;
                    }
                    this.end_search_mouse_select(cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if this.search_selecting {
                    this.update_search_mouse_select(event.position, cx);
                    return;
                }
                if !this.files_sash_drag {
                    return;
                }
                let Some(bounds) = this.files_body_bounds else {
                    return;
                };
                let h: f32 = bounds.size.height.into();
                if h <= 0.0 {
                    return;
                }
                let y: f32 = (event.position.y - bounds.origin.y).into();
                this.list_ratio = (y / h).clamp(0.35, 0.9);
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .h(px(32.0))
                    .px(px(theme::SPACE_2))
                    .border_b_1()
                    .border_color(theme::BORDER_SUBTLE)
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::TEXT_MUTED)
                            .child("Context"),
                    )
                    .child(
                        svg()
                            .path("icons/ui/panel-right.svg")
                            .size(px(ICON))
                            .text_color(theme::TEXT_MUTED),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .px(px(theme::SPACE_1))
                    .py(px(theme::SPACE_1))
                    .border_b_1()
                    .border_color(theme::BORDER_SUBTLE)
                    .child(self.tab_btn("ctx-tab-files", "Files", PanelTab::Files, cx))
                    .child(self.tab_btn("ctx-tab-info", "Info", PanelTab::Info, cx)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .p(px(theme::SPACE_1))
                    .child(match self.active_tab {
                        PanelTab::Files => self.render_files(cx),
                        PanelTab::Info => self.render_info(cx),
                    }),
            )
            .when_some(transfer_menu, |d, menu| d.child(menu))
            .when_some(entry_menu, |d, menu| d.child(menu))
            .when_some(path_bar_menu, |d, menu| d.child(menu))
            .when_some(self.render_transfer_settings(cx), |d, overlay| d.child(overlay))
    }
}

impl EventEmitter<ContextPanelEvent> for ContextPanel {}

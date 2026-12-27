//! Slide-over panel for browsing the host's files and moving them either way.

use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    deferred, div, ease_out_quint, prelude::*, px, relative, rgb, Animation, AnimationExt, App,
    ClickEvent, Context, Div, Entity, EntityInputHandler, EventEmitter, ExternalPaths, Focusable,
    KeyDownEvent, PathPromptOptions, Role, Stateful, Subscription, Task, Window,
};
use tokio::sync::mpsc;

use crate::icons;
use crate::integration::{FileRequests, FileSession, FileTransferBridge};
use crate::text_input::{Submitted, TextInput};
use crate::ui::{self, banner, button, icon, icon_button, row, theme, ButtonKind};

pub const WIDTH: f32 = 380.;
/// How long good news stays. Errors stay until dismissed.
const TOAST_TIME: Duration = Duration::from_secs(5);
const MAX_SUGGESTIONS: usize = 8;
const NO_FOLDER: &str = "Open a drive or folder on the host first";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    /// Names it in requests.
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcut {
    pub label: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub current_path: String,
    /// `None` at the top.
    pub parent_path: Option<String>,
    pub shortcuts: Vec<Shortcut>,
    pub entries: Vec<FileEntry>,
}

/// Remote paths are in the host's own style. An empty one is its list of drives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileTransferRequest {
    List(String),
    Upload {
        from: PathBuf,
        to_folder: String,
    },
    /// Under a name that is still free in `to_folder`.
    Download {
        from: FileEntry,
        to_folder: PathBuf,
    },
}

/// The remote path of `name` in `folder`.
pub fn join_remote(folder: &str, name: &str) -> Result<String, String> {
    if folder.is_empty() {
        return Err(NO_FOLDER.into());
    }
    let windows = folder.starts_with(r"\\") || folder.get(1..3) == Some(r":\");
    // Would name something else there.
    if windows && name.contains(['\\', '/', ':']) {
        return Err("Windows does not allow this file name".into());
    }
    let separator = if windows { '\\' } else { '/' };
    let folder = folder.strip_suffix(separator).unwrap_or(folder);
    Ok(format!("{folder}{separator}{name}"))
}

/// What to call a remote folder.
pub fn folder_label(path: &str) -> &str {
    match path {
        "" => "Drives",
        // Of hosts that share a single folder.
        "." => "Shared folder",
        path => path,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Upload,
    Download,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileTransferEvent {
    Listed {
        /// As requested.
        path: String,
        listing: Result<Listing, String>,
    },
    Started {
        id: u64,
        name: String,
        direction: Direction,
        total_bytes: u64,
    },
    Progress {
        id: u64,
        done_bytes: u64,
    },
    Ended {
        id: u64,
        /// Remote folder of an upload, local path of a download.
        result: Result<String, String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Transfer {
    id: u64,
    name: String,
    direction: Direction,
    done_bytes: u64,
    total_bytes: u64,
    result: Option<Result<String, String>>,
}

impl Transfer {
    fn fraction(&self) -> f32 {
        match (&self.result, self.total_bytes) {
            (Some(Ok(_)), _) => 1.0,
            (_, 0) => 0.0,
            (_, total) => (self.done_bytes as f32 / total as f32).min(1.0),
        }
    }

    fn end(&mut self, result: Result<String, String>) -> Toast {
        let name = &self.name;
        let toast = Toast {
            failed: result.is_err(),
            text: match (&result, self.direction) {
                (Ok(destination), Direction::Upload) => format!("Uploaded {name} to {destination}"),
                (Ok(destination), Direction::Download) => format!("Downloaded to {destination}"),
                (Err(error), Direction::Upload) => format!("Could not upload {name}: {error}"),
                (Err(error), Direction::Download) => format!("Could not download {name}: {error}"),
            },
        };
        self.result = Some(result);
        toast
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Toast {
    text: String,
    failed: bool,
}

/// What the user chose to upload.
#[derive(Debug, Default, PartialEq, Eq)]
struct Picked {
    files: Vec<PathBuf>,
    folders_skipped: bool,
}

impl Picked {
    fn from_drop(paths: &[PathBuf]) -> Self {
        let (folders, files): (Vec<_>, _) = paths.iter().cloned().partition(|path| path.is_dir());
        Self {
            files,
            folders_skipped: !folders.is_empty(),
        }
    }
}

/// Uploads since there were none, which share their toasts.
#[derive(Default)]
struct Batch {
    running: usize,
    /// Where each finished file went.
    folders: Vec<String>,
    folders_skipped: bool,
}

impl Batch {
    /// `last` is the only file, or the one that ended last.
    fn text(&self, last: &str) -> String {
        let skipped = if self.folders_skipped {
            " (folders skipped)"
        } else {
            ""
        };
        match self.folders.as_slice() {
            [] if self.running == 1 => format!("Uploading {last}…{skipped}"),
            [] => format!("Uploading {} files…{skipped}", self.running),
            [folder] => format!("Uploaded {last} to {folder}{skipped}"),
            [folder, others @ ..] if others.iter().all(|other| other == folder) => {
                let count = self.folders.len();
                format!("Uploaded {count} files to {folder}{skipped}")
            }
            folders => format!("Uploaded {} files{skipped}", folders.len()),
        }
    }
}

#[derive(Default)]
struct DrawerState {
    path: String,
    /// Where "up" leads. The folder it came from until the host has answered.
    parent: Option<String>,
    shortcuts: Vec<Shortcut>,
    /// The first listing only tells where the usual folders are.
    started: bool,
    /// The shortcut to open first, if the host has it. Otherwise that is its home folder.
    start: &'static str,
    /// `None` while loading.
    entries: Option<Result<Vec<FileEntry>, String>>,
    transfers: Vec<Transfer>,
    uploads: Batch,
    toast: Option<Toast>,
}

impl DrawerState {
    /// The first of these shortcuts that the host has.
    fn place(&self, labels: [&str; 2]) -> Option<&str> {
        let find = |label| self.shortcuts.iter().find(|place| place.label == label);
        let place = labels.into_iter().find_map(find)?;
        Some(&place.path)
    }

    /// Where dropped files go: to the open folder, or to the desktop while that is none.
    fn drop_folder(&self) -> Option<&str> {
        if self.path.is_empty() {
            self.place(["Desktop", "Home"])
        } else {
            Some(&self.path)
        }
    }

    fn start_uploads(&mut self, picked: &Picked) {
        self.uploads.running += picked.files.len();
        self.uploads.folders_skipped |= picked.folders_skipped;
        let batch = Batch {
            running: picked.files.len(),
            folders: Vec::new(),
            folders_skipped: picked.folders_skipped,
        };
        let name = picked.files.first().and_then(|file| file.file_name());
        self.toast = Some(Toast {
            text: batch.text(&name.unwrap_or_default().to_string_lossy()),
            failed: false,
        });
    }

    /// Tells of the files that made it once the last upload has ended.
    fn end_upload(&mut self, name: &str, result: &Result<String, String>) {
        self.uploads.running = self.uploads.running.saturating_sub(1);
        self.uploads.folders.extend(result.clone().ok());
        if self.uploads.running == 0 {
            let batch = std::mem::take(&mut self.uploads);
            if !batch.folders.is_empty() {
                self.show_toast(Toast {
                    text: batch.text(name),
                    failed: false,
                });
            }
        }
    }

    fn go_to(&mut self, path: String) {
        if path != self.path {
            self.parent = Some(std::mem::replace(&mut self.path, path));
        }
        self.entries = None;
    }

    /// Folders in the open one, and shortcuts, that `typed` may be about to name.
    fn suggestions(&self, typed: &str) -> Vec<Shortcut> {
        let typed = typed.trim().to_lowercase();
        let entries = self.entries.iter().flatten().flatten();
        let folders = entries.filter(|entry| entry.is_dir).map(|entry| Shortcut {
            label: entry.name.clone(),
            path: entry.path.clone(),
        });
        let mut found: Vec<Shortcut> = Vec::new();
        for place in folders.chain(self.shortcuts.iter().cloned()) {
            let known = found.iter().any(|other| other.path == place.path);
            let matches = place.label.to_lowercase().contains(&typed)
                || place.path.to_lowercase().starts_with(&typed);
            if matches && !known && place.path != self.path {
                found.push(place);
            }
        }
        found.sort_by_key(|place| {
            let starts = |text: &str| text.to_lowercase().starts_with(&typed);
            !(starts(&place.label) || starts(&place.path))
        });
        found.truncate(MAX_SUGGESTIONS);
        found
    }

    /// Returns whether the open folder should be listed again.
    fn apply(&mut self, event: FileTransferEvent) -> bool {
        match event {
            // A late answer for a folder the user already left.
            FileTransferEvent::Listed { path, .. } if path != self.path => {}
            FileTransferEvent::Listed {
                listing: Err(error),
                ..
            } => self.entries = Some(Err(error)),
            FileTransferEvent::Listed {
                listing: Ok(listing),
                ..
            } => {
                self.path = listing.current_path;
                self.parent = listing.parent_path;
                self.shortcuts = listing.shortcuts;
                self.entries = Some(Ok(listing.entries));
                if !std::mem::replace(&mut self.started, true) {
                    if let Some(start) = self.place([self.start, "Home"]).map(String::from) {
                        self.go_to(start);
                        return true;
                    }
                }
            }
            FileTransferEvent::Started {
                id,
                name,
                direction,
                total_bytes,
            } => self.transfers.push(Transfer {
                id,
                name,
                direction,
                done_bytes: 0,
                total_bytes,
                result: None,
            }),
            FileTransferEvent::Progress { id, done_bytes } => {
                if let Some(transfer) = self.transfer(id) {
                    transfer.done_bytes = done_bytes;
                }
            }
            FileTransferEvent::Ended { id, result } => {
                if let Some(transfer) = self.transfer(id) {
                    let (direction, name) = (transfer.direction, transfer.name.clone());
                    let toast = transfer.end(result.clone());
                    let uploaded = !toast.failed && direction == Direction::Upload;
                    if !uploaded {
                        self.show_toast(toast);
                    }
                    if direction == Direction::Upload {
                        self.end_upload(&name, &result);
                    }
                    return uploaded;
                }
            }
        }
        false
    }

    /// The rest of a batch must not hide that one of its files failed.
    fn show_toast(&mut self, toast: Toast) {
        if toast.failed || self.toast.as_ref().is_none_or(|old| !old.failed) {
            self.toast = Some(toast);
        }
    }

    fn transfer(&mut self, id: u64) -> Option<&mut Transfer> {
        self.transfers.iter_mut().find(|t| t.id == id)
    }
}

/// The user closed the drawer with its own button.
pub struct Closed;

impl EventEmitter<Closed> for FilesDrawer {}

pub struct FilesDrawer {
    state: DrawerState,
    /// Shows the open folder until the user types another.
    path_input: Entity<TextInput>,
    /// `None` when this build or the host has no file transfer.
    requests: Option<FileRequests>,
    /// Dropped before the host has told where its folders are.
    waiting: Vec<Picked>,
    /// Hides the toast unless it is about a failure.
    toast_timer: Task<()>,
    _events: Task<()>,
    _subscriptions: [Subscription; 2],
}

impl FilesDrawer {
    /// Opens the folder of the shortcut `start` first.
    pub fn new(
        bridge: Option<(&dyn FileTransferBridge, FileSession)>,
        start: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let path_input = cx.new(|cx| TextInput::new("Folder", "Type a path", "", cx));
        let (sender, mut events) = mpsc::unbounded_channel();
        let drawer = Self {
            state: DrawerState {
                start,
                ..Default::default()
            },
            requests: bridge.map(|(bridge, session)| bridge.open(session, sender)),
            waiting: Vec::new(),
            toast_timer: Task::ready(()),
            _subscriptions: [
                // The suggestions follow the text.
                cx.observe(&path_input, |_, _, cx| cx.notify()),
                cx.subscribe_in(
                    &path_input,
                    window,
                    |this, input, _: &Submitted, window, cx| {
                        let path = input.read(cx).text().trim().to_owned();
                        this.open_folder(path, window, cx);
                    },
                ),
            ],
            path_input,
            _events: cx.spawn_in(window, async move |this, cx| {
                while let Some(event) = events.recv().await {
                    let update = this.update_in(cx, |this, window, cx| {
                        let untouched = !this.path_edited(cx);
                        let ended = matches!(event, FileTransferEvent::Ended { .. });
                        if this.state.apply(event) {
                            this.request(FileTransferRequest::List(this.state.path.clone()));
                        }
                        if untouched && this.path_edited(cx) {
                            this.show_path(window, cx);
                        }
                        if ended {
                            this.start_toast_timer(cx);
                        }
                        this.upload_waiting(cx);
                        cx.notify();
                    });
                    if update.is_err() {
                        return;
                    }
                }
            }),
        };
        drawer.request(FileTransferRequest::List(String::new()));
        drawer
    }

    fn request(&self, request: FileTransferRequest) {
        if let Some(requests) = &self.requests {
            requests(request);
        }
    }

    fn open_folder(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        self.state.go_to(path.clone());
        self.request(FileTransferRequest::List(path));
        self.show_path(window, cx);
        cx.notify();
    }

    /// Whether the path field holds something else than the open folder.
    fn path_edited(&self, cx: &App) -> bool {
        self.path_input.read(cx).text() != self.state.path
    }

    fn show_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = &self.state.path;
        self.path_input.update(cx, |input, cx| {
            let all = 0..input.text().encode_utf16().count();
            input.replace_text_in_range(Some(all), path, window, cx);
        });
    }

    fn suggestions(&self, window: &Window, cx: &App) -> Vec<Shortcut> {
        let input = self.path_input.read(cx);
        if self.path_edited(cx) && input.focus_handle(cx).is_focused(window) {
            self.state.suggestions(input.text())
        } else {
            Vec::new()
        }
    }

    /// Tab takes the first suggestion. Without one it moves the focus, as anywhere else.
    fn complete_path(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key != "tab" || event.keystroke.modifiers.modified() {
            return;
        }
        if let Some(place) = self.suggestions(window, cx).into_iter().next() {
            self.open_folder(place.path, window, cx);
            cx.stop_propagation();
        }
    }

    fn start_toast_timer(&mut self, cx: &mut Context<Self>) {
        self.toast_timer = match &self.state.toast {
            Some(toast) if !toast.failed => cx.spawn(async move |this, cx| {
                cx.background_executor().timer(TOAST_TIME).await;
                let _ = this.update(cx, |this, cx| this.dismiss_toast(cx));
            }),
            _ => Task::ready(()),
        };
    }

    fn dismiss_toast(&mut self, cx: &mut Context<Self>) {
        self.state.toast = None;
        cx.notify();
    }

    /// Shown by the session, so that it is seen while the drawer is closed too.
    pub fn toast(&self, cx: &mut Context<Self>) -> Option<Div> {
        let toast = self.state.toast.clone()?;
        let color = if toast.failed {
            theme::DANGER
        } else {
            theme::ONLINE
        };
        let dismiss = cx.listener(|this, _, _, cx| this.dismiss_toast(cx));
        Some(banner("dismiss-toast", toast.text, color, dismiss))
    }

    /// Whether files can be uploaded.
    fn available(&self) -> bool {
        self.requests.is_some()
    }

    fn can_upload(&self) -> bool {
        self.available() && !self.state.path.is_empty()
    }

    /// What dropping files would do.
    pub fn drop_hint(&self) -> String {
        match (self.state.drop_folder(), &self.state.entries) {
            (Some(folder), _) => format!("Drop to upload to {}", folder_label(folder)),
            (None, Some(Ok(_))) => NO_FOLDER.into(),
            (None, _) => "Drop to upload".into(),
        }
    }

    /// Uploads files dropped on the window.
    pub fn drop_files(&mut self, dropped: &ExternalPaths, cx: &mut Context<Self>) {
        let picked = Picked::from_drop(dropped.paths());
        if picked.files.is_empty() {
            if picked.folders_skipped {
                self.fail("Only files can be dropped (folders skipped)".into(), cx);
            }
            return;
        }
        self.waiting.push(picked);
        if self.state.drop_folder().is_none() && matches!(self.state.entries, Some(Err(_))) {
            self.state.entries = None;
            self.request(FileTransferRequest::List(self.state.path.clone()));
        }
        self.upload_waiting(cx);
    }

    /// Once it is known where to.
    fn upload_waiting(&mut self, cx: &mut Context<Self>) {
        if self.waiting.is_empty() {
            return;
        }
        if let Some(folder) = self.state.drop_folder().map(String::from) {
            for picked in std::mem::take(&mut self.waiting) {
                self.upload_all(picked, folder.clone(), cx);
            }
        } else if let Some(entries) = &self.state.entries {
            let reason = entries.as_ref().err().map_or(NO_FOLDER, String::as_str);
            let error = format!("Could not upload: {reason}");
            self.waiting.clear();
            self.fail(error, cx);
        }
    }

    fn upload_all(&mut self, picked: Picked, to: String, cx: &mut Context<Self>) {
        self.state.start_uploads(&picked);
        self.start_toast_timer(cx);
        cx.notify();
        for from in picked.files {
            let to_folder = to.clone();
            self.request(FileTransferRequest::Upload { from, to_folder });
        }
    }

    fn upload(&mut self, cx: &mut Context<Self>) {
        let to_folder = self.state.path.clone();
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Upload".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(picked) = picked.await else { return };
            let _ = this.update(cx, |this, cx| match picked {
                Ok(Some(files)) => {
                    let picked = Picked {
                        files,
                        folders_skipped: false,
                    };
                    this.upload_all(picked, to_folder, cx);
                }
                Ok(None) => {}
                Err(error) => this.fail(error.to_string(), cx),
            });
        })
        .detach();
    }

    fn download(&mut self, from: FileEntry, cx: &mut Context<Self>) {
        let Some(to_folder) = dirs::download_dir() else {
            return self.fail("This computer has no Downloads folder".into(), cx);
        };
        self.dismiss_toast(cx);
        self.request(FileTransferRequest::Download { from, to_folder });
    }

    fn fail(&mut self, error: String, cx: &mut Context<Self>) {
        self.state.show_toast(Toast {
            text: error,
            failed: true,
        });
        self.toast_timer = Task::ready(());
        cx.notify();
    }

    /// Where the drawer is, and the ways out of there.
    fn header(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let state = &self.state;
        let available = self.available();
        let up = state.parent.clone();
        let close = icon_button(
            "close-files",
            icons::CLOSE,
            "Close files",
            ButtonKind::Secondary,
        )
        .on_click(cx.listener(|_, _, _, cx| cx.emit(Closed)));
        let bar = div()
            .flex()
            .items_center()
            .gap_1()
            .when(available, |bar| {
                bar.child(
                    tool("up", icons::ARROW_UP, "Up one folder", up.is_some()).when_some(
                        up,
                        |button, path| {
                            button.on_click(cx.listener(move |this, _, window, cx| {
                                this.open_folder(path.clone(), window, cx);
                            }))
                        },
                    ),
                )
                .child(
                    div()
                        .debug_selector(|| "path".into())
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .on_key_down(cx.listener(Self::complete_path))
                        .child(self.path_input.clone())
                        .children(self.suggestion_list(window, cx)),
                )
                .child(
                    tool(
                        "upload",
                        icons::UPLOAD,
                        "Upload files to this folder",
                        self.can_upload(),
                    )
                    .when(self.can_upload(), |button| {
                        button.on_click(cx.listener(|this, _, _, cx| this.upload(cx)))
                    }),
                )
            })
            .when(!available, |bar| bar.justify_end())
            .child(close);
        let shortcuts = state.shortcuts.iter().enumerate().map(|(index, place)| {
            let kind = if place.path == state.path {
                ButtonKind::On
            } else {
                ButtonKind::Secondary
            };
            let path = place.path.clone();
            button(("shortcut", index), place.label.clone(), kind, true)
                .h(px(24.))
                .px_2()
                .text_size(px(12.))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_folder(path.clone(), window, cx);
                }))
        });
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .child(bar)
            .when(!state.shortcuts.is_empty(), |header| {
                header.child(div().flex().flex_wrap().gap_1().children(shortcuts))
            })
    }

    fn suggestion_list(&self, window: &Window, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let suggestions = self.suggestions(window, cx);
        if suggestions.is_empty() {
            return None;
        }
        let items = suggestions.into_iter().enumerate().map(|(index, place)| {
            // Not focusable, because the list is there only while the field has the focus.
            div()
                .id(("suggestion", index))
                .debug_selector(|| format!("suggestion-{index}"))
                .role(Role::ListItem)
                .aria_label(place.path.clone())
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .py_1()
                .rounded_sm()
                .cursor_pointer()
                .hover(|style| style.bg(rgb(theme::BORDER)))
                .child(
                    div()
                        .flex_none()
                        .max_w(px(140.))
                        .truncate()
                        .child(place.label),
                )
                .child(ui::muted(place.path.clone()).flex_1().min_w_0().truncate())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_folder(place.path.clone(), window, cx);
                }))
        });
        let list = div()
            .absolute()
            .top(px(40.))
            .left_0()
            .right_0()
            .occlude()
            .p_1()
            .rounded_md()
            .border_1()
            .border_color(rgb(theme::BORDER))
            .bg(rgb(theme::RAISED))
            .shadow_lg()
            .text_size(px(13.))
            .children(items);
        // Above the files, which come later.
        Some(deferred(list))
    }

    fn entries(&self, entries: &[FileEntry], cx: &mut Context<Self>) -> Div {
        div().children(entries.iter().enumerate().map(|(index, entry)| {
            let base = row(index == 0)
                .id(("entry", index))
                .debug_selector(|| format!("entry-{index}"))
                .group("entry")
                .role(Role::ListItem)
                .aria_label(entry.name.clone())
                .when(entry.is_dir, |entry| entry.aria_description("Folder"))
                .tab_index(0)
                .h(px(40.))
                .py_0()
                .hover(|style| style.bg(rgb(theme::RAISED)))
                .focus_visible(|style| style.bg(rgb(theme::BORDER)))
                .child(if entry.is_dir {
                    icon(icons::FOLDER, 16., theme::ACCENT_BRIGHT)
                } else {
                    icon(icons::FILE, 16., theme::FAINT)
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(entry.name.clone()),
                );
            let clicked = entry.clone();
            if entry.is_dir {
                return base
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_folder(clicked.path.clone(), window, cx)
                    }));
            }
            let from_keyboard = entry.clone();
            base.child(ui::muted(format_bytes(entry.size)))
                .child(
                    icon_button(
                        ("download", index),
                        icons::DOWNLOAD,
                        format!("Download {}", entry.name),
                        ButtonKind::Secondary,
                    )
                    .invisible()
                    .group_hover("entry", |style| style.visible())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.download(clicked.clone(), cx);
                    })),
                )
                // The keyboard cannot reach the button, which is hidden without a pointer.
                .on_click(cx.listener(move |this, event, _, cx| {
                    if matches!(event, ClickEvent::Keyboard(_)) {
                        this.download(from_keyboard.clone(), cx);
                    }
                }))
        }))
    }

    fn transfers(&self) -> Div {
        div().children(
            self.state
                .transfers
                .iter()
                .rev()
                .enumerate()
                .map(|(index, transfer)| {
                    let verb = match transfer.direction {
                        Direction::Upload => "Uploading",
                        Direction::Download => "Downloading",
                    };
                    let (status, color) = match &transfer.result {
                        None => (
                            format!(
                                "{verb} {} of {}",
                                format_bytes(transfer.done_bytes),
                                format_bytes(transfer.total_bytes)
                            ),
                            theme::ACCENT,
                        ),
                        Some(Ok(_)) => ("Done".into(), theme::ONLINE),
                        Some(Err(error)) => (error.clone(), theme::DANGER),
                    };
                    row(index == 0)
                        .flex_col()
                        .items_start()
                        .gap_1()
                        .child(div().w_full().truncate().child(transfer.name.clone()))
                        .child(
                            div()
                                .w_full()
                                .h(px(4.))
                                .rounded_full()
                                .bg(rgb(theme::BORDER))
                                .child(
                                    div()
                                        .h_full()
                                        .rounded_full()
                                        .bg(rgb(color))
                                        .w(relative(transfer.fraction())),
                                ),
                        )
                        .child(ui::muted(status))
                }),
        )
    }
}

impl Render for FilesDrawer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let available = self.available();
        let drop_folder = self.state.drop_folder();
        let hint = if let Some(folder) = drop_folder {
            let folder = folder_label(folder);
            format!("Drop files here to upload them to {folder}")
        } else {
            "Open a drive or folder to upload files to it.".into()
        };
        let list = match &self.state.entries {
            _ if !available => ui::muted("File transfer is not available with this host.").p_4(),
            None => ui::muted("Loading…").p_4(),
            Some(Err(error)) => ui::muted(error.clone())
                .flex()
                .flex_col()
                .items_start()
                .gap_3()
                .p_4()
                .child(
                    button("retry", "Try again", ButtonKind::Secondary, true).on_click(
                        cx.listener(|this, _, window, cx| {
                            this.open_folder(this.state.path.clone(), window, cx);
                        }),
                    ),
                ),
            Some(Ok(entries)) if entries.is_empty() => ui::muted("This folder is empty.").p_4(),
            Some(Ok(entries)) => self.entries(entries, cx),
        };
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .w(px(WIDTH))
            .occlude()
            .flex()
            .flex_col()
            .bg(rgb(theme::SURFACE))
            .border_l_1()
            .border_color(rgb(theme::BORDER))
            .when(available && drop_folder.is_some(), |drawer| {
                drawer.drag_over::<ExternalPaths>(|style, _, _, _| {
                    style
                        .bg(rgb(theme::RAISED))
                        .border_color(rgb(theme::ACCENT))
                })
            })
            .when(available, |drawer| {
                drawer.on_drop(cx.listener(|this, dropped, _, cx| this.drop_files(dropped, cx)))
            })
            .child(self.header(window, cx))
            .child(
                div()
                    .id("entries")
                    .flex_1()
                    .overflow_y_scroll()
                    .border_t_1()
                    .border_b_1()
                    .border_color(rgb(theme::BORDER))
                    .child(list),
            )
            .child(
                div()
                    .id("transfers")
                    .flex_none()
                    .max_h(px(220.))
                    .overflow_y_scroll()
                    .child(self.transfers()),
            )
            .when(available, |drawer| {
                drawer.child(ui::muted(hint).px_3().py_2())
            })
            .with_animation(
                "slide-in",
                Animation::new(Duration::from_millis(180)).with_easing(ease_out_quint()),
                |drawer, progress| drawer.right(px(-WIDTH * (1. - progress))),
            )
    }
}

/// A button of the header. As with `button`, a disabled one must not get a click handler.
fn tool(id: &'static str, path: &'static str, name: &'static str, enabled: bool) -> Stateful<Div> {
    icon_button(id, path, name, ButtonKind::Secondary)
        .when(!enabled, |button| button.opacity(0.45).cursor_default())
}

fn format_bytes(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 1000.0 {
            let decimals = usize::from(unit != "B" && value < 10.0);
            return format!("{value:.decimals$} {unit}");
        }
        value /= 1000.0;
    }
    format!("{value:.1} TB")
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use gpui::{Bounds, Modifiers, Pixels, TestAppContext, VisualTestContext};

    use super::*;

    fn listing(current: &str, parent: Option<&str>) -> Listing {
        let place = |label: &str, path: &str| Shortcut {
            label: label.into(),
            path: path.into(),
        };
        Listing {
            current_path: current.into(),
            parent_path: parent.map(String::from),
            shortcuts: vec![place("Drives", ""), place("Home", r"C:\Users\me")],
            entries: vec![],
        }
    }

    #[test]
    fn remote_paths_follow_the_style_of_the_host() {
        for (folder, joined) in [
            (r"C:\Users\Alice", r"C:\Users\Alice\pic.png"),
            (r"C:\", r"C:\pic.png"),
            (r"\\nas\share\", r"\\nas\share\pic.png"),
            ("/Users/foo", "/Users/foo/pic.png"),
            ("/", "/pic.png"),
            (".", "./pic.png"),
        ] {
            assert_eq!(join_remote(folder, "pic.png"), Ok(joined.into()));
        }
        let refused = join_remote("", "pic.png").unwrap_err();
        assert_eq!(refused, "Open a drive or folder on the host first");
        assert!(join_remote(r"C:\", r"a\b").is_err());
        assert_eq!(join_remote("/", r"a\b"), Ok(r"/a\b".into()));
    }

    #[test]
    fn late_listings_are_ignored() {
        let mut state = DrawerState::default();
        state.go_to("/Documents".into());
        state.apply(FileTransferEvent::Listed {
            path: "".into(),
            listing: Ok(listing("/", None)),
        });
        assert_eq!(state.entries, None);
        state.apply(FileTransferEvent::Listed {
            path: "/Documents".into(),
            listing: Err("Access denied".into()),
        });
        assert_eq!(state.entries, Some(Err("Access denied".into())));
    }

    /// Stands in for a host that answers when told to.
    #[derive(Clone, Default)]
    struct FakeHost {
        requests: Rc<RefCell<Vec<FileTransferRequest>>>,
        events: Rc<RefCell<Option<mpsc::UnboundedSender<FileTransferEvent>>>>,
    }

    impl FileTransferBridge for FakeHost {
        fn open(
            &self,
            _: FileSession,
            events: mpsc::UnboundedSender<FileTransferEvent>,
        ) -> FileRequests {
            *self.events.borrow_mut() = Some(events);
            let requests = self.requests.clone();
            Box::new(move |request| requests.borrow_mut().push(request))
        }
    }

    const HOME: &str = r"C:\Users\me";

    impl FakeHost {
        fn asked(&self) -> Vec<FileTransferRequest> {
            self.requests.take()
        }

        /// Checks what was asked for, and answers.
        fn answer(&self, path: &str, listing: Result<Listing, String>, cx: &mut VisualTestContext) {
            assert_eq!(self.asked(), [FileTransferRequest::List(path.into())]);
            let path = path.into();
            let event = FileTransferEvent::Listed { path, listing };
            self.events.borrow().as_ref().unwrap().send(event).unwrap();
            cx.run_until_parked();
        }

        /// Opens a drawer at the home folder, with a folder "Downloads" and a file "notes.txt".
        fn drawer<'a>(
            &self,
            cx: &'a mut TestAppContext,
        ) -> (Entity<FilesDrawer>, &'a mut VisualTestContext) {
            cx.update(crate::text_input::bind_keys);
            let session = FileSession {
                address: "desk:7890".into(),
                cert_sha256: [0; 32],
                token: "t0k".into(),
            };
            let (drawer, cx) = cx.add_window_view(|window, cx| {
                window.activate_window();
                FilesDrawer::new(Some((self, session)), "Home", window, cx)
            });
            self.answer("", Ok(listing("", None)), cx);
            let mut home = listing(HOME, Some(r"C:\Users"));
            home.entries = ["Downloads", "notes.txt"].map(entry).into();
            self.answer(HOME, Ok(home), cx);
            // The drawer slides in.
            cx.executor().advance_clock(Duration::from_millis(200));
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            (drawer, cx)
        }
    }

    fn entry(name: &str) -> FileEntry {
        FileEntry {
            name: name.into(),
            path: format!(r"{HOME}\{name}"),
            is_dir: !name.contains('.'),
            size: 1,
        }
    }

    fn bounds(selector: &'static str, cx: &mut VisualTestContext) -> Bounds<Pixels> {
        cx.debug_bounds(selector)
            .unwrap_or_else(|| panic!("no {selector}"))
    }

    fn click(selector: &'static str, cx: &mut VisualTestContext) {
        let position = bounds(selector, cx).center();
        cx.simulate_mouse_move(position, None, Modifiers::none());
        cx.simulate_click(position, Modifiers::none());
        cx.run_until_parked();
    }

    fn path_text(drawer: &Entity<FilesDrawer>, cx: &VisualTestContext) -> String {
        drawer.read_with(cx, |drawer, cx| drawer.path_input.read(cx).text().into())
    }

    /// Replaces what the path field holds.
    fn type_path(path: &str, drawer: &Entity<FilesDrawer>, cx: &mut VisualTestContext) {
        drawer.update_in(cx, |drawer, window, cx| {
            drawer.path_input.focus_handle(cx).focus(window, cx);
        });
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-a"
        } else {
            "ctrl-a"
        });
        cx.simulate_input(path);
        cx.run_until_parked();
    }

    #[gpui::test]
    fn browsing_starts_at_home_and_goes_up_to_the_drives(cx: &mut TestAppContext) {
        let host = FakeHost::default();
        let (drawer, cx) = host.drawer(cx);
        assert_eq!(path_text(&drawer, cx), HOME);
        click("up", cx);
        host.answer(r"C:\Users", Ok(listing(r"C:\Users", Some(r"C:\"))), cx);
        click("up", cx);
        host.answer(r"C:\", Ok(listing(r"C:\", Some(""))), cx);
        click("up", cx);
        host.answer("", Ok(listing("", None)), cx);
        assert_eq!(path_text(&drawer, cx), "");
        // There is nothing above.
        click("up", cx);
        assert_eq!(host.asked(), []);

        // A folder that cannot be read leads back.
        type_path(HOME, &drawer, cx);
        cx.simulate_keystrokes("enter");
        host.answer(HOME, Err("access denied".into()), cx);
        click("up", cx);
        host.answer("", Ok(listing("", None)), cx);
    }

    #[gpui::test]
    fn typed_paths_open_and_follow_the_host(cx: &mut TestAppContext) {
        let host = FakeHost::default();
        let (drawer, cx) = host.drawer(cx);
        type_path(" c:/windows ", &drawer, cx);
        cx.simulate_keystrokes("enter");
        // The host has its own spelling.
        let windows = listing(r"C:\Windows", Some(r"C:\"));
        host.answer("c:/windows", Ok(windows.clone()), cx);
        assert_eq!(path_text(&drawer, cx), r"C:\Windows");

        // An answer leaves alone what the user is typing meanwhile.
        type_path("d:", &drawer, cx);
        cx.simulate_keystrokes("enter");
        cx.simulate_input("x");
        host.answer("d:", Ok(windows), cx);
        assert_eq!(path_text(&drawer, cx), "d:x");
    }

    #[gpui::test]
    fn suggestions_open_with_tab_or_a_click(cx: &mut TestAppContext) {
        let host = FakeHost::default();
        let (drawer, cx) = host.drawer(cx);
        let downloads = format!(r"{HOME}\Downloads");
        type_path(HOME, &drawer, cx);
        assert!(cx.debug_bounds("suggestion-0").is_none());
        for accept in ["click", "tab"] {
            drawer.update(cx, |drawer, _| {
                drawer.state.path = HOME.into();
                drawer.state.entries = Some(Ok(vec![entry("Downloads")]));
            });
            type_path("down", &drawer, cx);
            if accept == "tab" {
                cx.simulate_keystrokes("tab");
            } else {
                click("suggestion-0", cx);
            }
            assert_eq!(path_text(&drawer, cx), downloads);
            host.answer(&downloads, Ok(listing(&downloads, Some(HOME))), cx);
            assert!(cx.debug_bounds("suggestion-0").is_none());
        }
        // Typing goes on in the field.
        assert!(drawer.update_in(cx, |drawer, window, cx| {
            drawer.path_input.focus_handle(cx).is_focused(window)
        }));
    }

    #[test]
    fn suggestions_match_folders_and_shortcuts() {
        let mut state = DrawerState {
            path: HOME.into(),
            shortcuts: listing("", None).shortcuts,
            ..Default::default()
        };
        // While the folder is loading there are the shortcuts.
        let labels = |state: &DrawerState, typed: &str| -> Vec<String> {
            let found = state.suggestions(typed).into_iter();
            found.map(|place| place.label).collect()
        };
        assert_eq!(labels(&state, "D"), ["Drives"]);
        let names = ["My Downloads", "Downloads", "down.txt"];
        state.entries = Some(Ok(names.map(entry).into()));
        assert_eq!(labels(&state, "DOWN"), ["Downloads", "My Downloads"]);
        assert_eq!(labels(&state, r"c:\users\ME\d"), ["Downloads"]);
        // The open folder is no suggestion, and neither is a place twice.
        assert_eq!(labels(&state, "home"), [""; 0]);
        state.shortcuts.push(Shortcut {
            label: "Downloads".into(),
            path: entry("Downloads").path,
        });
        assert_eq!(labels(&state, "downloads"), ["Downloads", "My Downloads"]);
    }

    #[gpui::test]
    fn files_download_from_their_row(cx: &mut TestAppContext) {
        let host = FakeHost::default();
        let (_drawer, cx) = host.drawer(cx);
        let downloads = |host: &FakeHost| {
            let asked = host.asked().into_iter();
            let names = asked.map(|request| match request {
                FileTransferRequest::Download { from, .. } => from.name,
                other => panic!("{other:?}"),
            });
            names.collect::<Vec<_>>()
        };
        // Folders have no such button, and a click on the row itself is none on it.
        assert!(cx.debug_bounds("download-0").is_none());
        click("entry-1", cx);
        assert_eq!(downloads(&host), [""; 0]);
        // The button is hidden, and so dead, until the pointer is on the row.
        let button = bounds("download-1", cx).center();
        let elsewhere = bounds("up", cx).center();
        cx.simulate_mouse_move(elsewhere, None, Modifiers::none());
        cx.run_until_parked();
        cx.simulate_click(button, Modifiers::none());
        assert_eq!(downloads(&host), [""; 0]);
        click("download-1", cx);
        assert_eq!(downloads(&host), ["notes.txt"]);

        // From the keyboard. The click only moves the focus.
        click("entry-1", cx);
        assert_eq!(downloads(&host), [""; 0]);
        let keystroke = gpui::Keystroke::parse("enter").unwrap();
        cx.simulate_event(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(gpui::KeyUpEvent { keystroke });
        assert_eq!(downloads(&host), ["notes.txt"]);
    }

    #[test]
    fn transfers_progress_and_uploads_refresh_the_folder() {
        let mut state = DrawerState::default();
        for (id, direction) in [(1, Direction::Upload), (2, Direction::Download)] {
            state.apply(FileTransferEvent::Started {
                id,
                name: "a.txt".into(),
                direction,
                total_bytes: 200,
            });
        }
        state.apply(FileTransferEvent::Progress {
            id: 1,
            done_bytes: 50,
        });
        assert_eq!(state.transfers[0].fraction(), 0.25);
        assert_eq!(state.transfers[1].fraction(), 0.0);

        let ended = |id, result| FileTransferEvent::Ended { id, result };
        assert!(state.apply(ended(1, Ok("Documents".into()))));
        assert_eq!(state.transfers[0].fraction(), 1.0);
        assert!(!state.apply(ended(2, Ok("a.txt".into()))));
    }

    #[test]
    fn toasts_tell_how_transfers_ended() {
        let mut state = DrawerState::default();
        let mut end = |id, direction, result: Result<&str, &str>| {
            state.apply(FileTransferEvent::Started {
                id,
                name: "a.txt".into(),
                direction,
                total_bytes: 1,
            });
            let result = result.map(String::from).map_err(String::from);
            state.apply(FileTransferEvent::Ended { id, result });
            state.toast.clone().unwrap()
        };
        let toast = |text: &str, failed| Toast {
            text: text.into(),
            failed,
        };
        assert_eq!(
            end(1, Direction::Download, Ok("C:/Downloads/a.txt")),
            toast("Downloaded to C:/Downloads/a.txt", false)
        );
        assert_eq!(
            end(2, Direction::Upload, Ok("Documents")),
            toast("Uploaded a.txt to Documents", false)
        );
        let failure = toast("Could not upload a.txt: it exists", true);
        assert_eq!(end(3, Direction::Upload, Err("it exists")), failure);
        assert_eq!(end(4, Direction::Upload, Ok("Documents")), failure);
        let newer = toast("Could not download a.txt: gone", true);
        assert_eq!(end(5, Direction::Download, Err("gone")), newer);
    }

    #[test]
    fn dropped_files_go_to_the_open_folder_or_the_desktop() {
        for (desktop, dropped_to) in [
            (r"C:\Users\me\Desktop", r"C:\Users\me\Desktop\a.txt"),
            ("/Users/me/Desktop", "/Users/me/Desktop/a.txt"),
        ] {
            let mut answer = listing("", None);
            // What the host's service, which has no user, answers.
            answer.shortcuts.truncate(1);
            let first = |answer: &Listing| {
                let mut state = DrawerState {
                    start: "Desktop",
                    ..Default::default()
                };
                let listing = Ok(answer.clone());
                let path = String::new();
                let again = state.apply(FileTransferEvent::Listed { path, listing });
                (state, again)
            };
            let (state, again) = first(&answer);
            assert_eq!((state.drop_folder(), again), (None, false));

            answer.shortcuts = listing("", None).shortcuts;
            let (state, again) = first(&answer);
            assert_eq!((state.drop_folder(), again), (Some(HOME), true));

            answer.shortcuts.push(Shortcut {
                label: "Desktop".into(),
                path: desktop.into(),
            });
            let (mut state, again) = first(&answer);
            assert!(again);
            let folder = state.drop_folder().unwrap();
            assert_eq!(join_remote(folder, "a.txt"), Ok(dropped_to.into()));

            state.go_to("/srv".into());
            assert_eq!(state.drop_folder(), Some("/srv"));
            // The list of drives takes no files.
            state.go_to(String::new());
            assert_eq!(state.drop_folder(), Some(desktop));
        }
    }

    #[test]
    fn folders_are_left_out_of_a_drop() {
        let dir = tempfile::tempdir().unwrap();
        let (file, folder) = (dir.path().join("a.txt"), dir.path().join("b"));
        std::fs::write(&file, "a").unwrap();
        std::fs::create_dir(&folder).unwrap();
        let picked = |files: &[&PathBuf], folders_skipped| Picked {
            files: files.iter().copied().cloned().collect(),
            folders_skipped,
        };
        for (dropped, expected) in [
            (vec![file.clone()], picked(&[&file], false)),
            (vec![folder.clone(), file.clone()], picked(&[&file], true)),
            (vec![folder], picked(&[], true)),
        ] {
            assert_eq!(Picked::from_drop(&dropped), expected);
        }
    }

    #[test]
    fn uploads_of_a_batch_share_their_toasts() {
        let mut state = DrawerState::default();
        let mut id = 0;
        // Returns the toasts from the start and after each file.
        let mut batch = |results: &[Result<&str, &str>], folders_skipped| {
            let name = |index| format!("{index}.txt");
            let picked = Picked {
                files: (0..results.len()).map(|i| name(i).into()).collect(),
                folders_skipped,
            };
            state.start_uploads(&picked);
            let mut toasts = vec![state.toast.clone().unwrap().text];
            for (index, result) in results.iter().enumerate() {
                id += 1;
                state.apply(FileTransferEvent::Started {
                    id,
                    name: name(index),
                    direction: Direction::Upload,
                    total_bytes: 1,
                });
                let result = result.map(String::from).map_err(String::from);
                state.apply(FileTransferEvent::Ended { id, result });
                toasts.push(state.toast.clone().unwrap().text);
            }
            toasts
        };
        assert_eq!(
            batch(&[Ok("/d")], false),
            ["Uploading 0.txt…", "Uploaded 0.txt to /d"]
        );
        assert_eq!(
            batch(&[Ok("/d"), Ok("/d")], true),
            [
                "Uploading 2 files… (folders skipped)",
                "Uploading 2 files… (folders skipped)",
                "Uploaded 2 files to /d (folders skipped)"
            ]
        );
        assert_eq!(batch(&[Ok("/d"), Ok("/e")], false)[2], "Uploaded 2 files");
        // A failure stays, but only until the next batch.
        let failed = "Could not upload 0.txt: it exists";
        assert_eq!(
            batch(&[Err("it exists"), Ok("/d")], false),
            ["Uploading 2 files…", failed, failed]
        );
        assert_eq!(batch(&[Ok("/d")], false)[1], "Uploaded 0.txt to /d");
    }

    #[test]
    fn sizes_are_readable() {
        for (bytes, expected) in [
            (0, "0 B"),
            (999, "999 B"),
            (1500, "1.5 KB"),
            (25_000_000, "25 MB"),
            (3_000_000_000_000, "3.0 TB"),
        ] {
            assert_eq!(format_bytes(bytes), expected);
        }
    }
}

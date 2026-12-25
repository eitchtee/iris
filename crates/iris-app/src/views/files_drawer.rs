//! Slide-over panel for browsing the host's files and moving them either way.

use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    div, ease_out_quint, prelude::*, px, relative, rgb, Animation, AnimationExt, Context, Div,
    ExternalPaths, PathPromptOptions, Role, Task, Window,
};
use tokio::sync::mpsc;

use crate::integration::{FileRequests, FileSession, FileTransferBridge};
use crate::ui::{self, banner, button, row, theme, ButtonKind};

pub const WIDTH: f32 = 380.;
/// How long good news stays. Errors stay until dismissed.
const TOAST_TIME: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

/// Remote paths are folder names from the host's top level, so no separator is assumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileTransferRequest {
    List(Vec<String>),
    Upload {
        from: PathBuf,
        to_folder: Vec<String>,
    },
    Download {
        from: Vec<String>,
        to: PathBuf,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Upload,
    Download,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileTransferEvent {
    Listed {
        path: Vec<String>,
        entries: Result<Vec<FileEntry>, String>,
    },
    Started {
        id: u64,
        name: String,
        direction: Direction,
        total_bytes: u64,
        /// Remote folder of an upload, local path of a download.
        destination: String,
    },
    Progress {
        id: u64,
        done_bytes: u64,
    },
    Ended {
        id: u64,
        result: Result<(), String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Transfer {
    id: u64,
    name: String,
    direction: Direction,
    done_bytes: u64,
    total_bytes: u64,
    destination: String,
    result: Option<Result<(), String>>,
}

impl Transfer {
    fn fraction(&self) -> f32 {
        match (&self.result, self.total_bytes) {
            (Some(Ok(())), _) => 1.0,
            (_, 0) => 0.0,
            (_, total) => (self.done_bytes as f32 / total as f32).min(1.0),
        }
    }

    fn end(&mut self, result: Result<(), String>) -> Toast {
        let Self {
            name, destination, ..
        } = self;
        let toast = Toast {
            failed: result.is_err(),
            text: match (&result, self.direction) {
                (Ok(()), Direction::Upload) => format!("Uploaded {name} to {destination}"),
                (Ok(()), Direction::Download) => format!("Downloaded to {destination}"),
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

#[derive(Default)]
struct DrawerState {
    path: Vec<String>,
    /// `None` while loading.
    entries: Option<Result<Vec<FileEntry>, String>>,
    /// Name of the chosen file in the current folder.
    selected: Option<String>,
    transfers: Vec<Transfer>,
    toast: Option<Toast>,
}

impl DrawerState {
    fn go_to(&mut self, path: Vec<String>) {
        self.path = path;
        self.entries = None;
        self.selected = None;
    }

    /// Returns whether the open folder should be listed again.
    fn apply(&mut self, event: FileTransferEvent) -> bool {
        match event {
            // A late answer for a folder the user already left.
            FileTransferEvent::Listed { path, .. } if path != self.path => {}
            FileTransferEvent::Listed { entries, .. } => self.entries = Some(entries),
            FileTransferEvent::Started {
                id,
                name,
                direction,
                total_bytes,
                destination,
            } => self.transfers.push(Transfer {
                id,
                name,
                direction,
                done_bytes: 0,
                total_bytes,
                destination,
                result: None,
            }),
            FileTransferEvent::Progress { id, done_bytes } => {
                if let Some(transfer) = self.transfer(id) {
                    transfer.done_bytes = done_bytes;
                }
            }
            FileTransferEvent::Ended { id, result } => {
                if let Some(transfer) = self.transfer(id) {
                    let direction = transfer.direction;
                    let toast = transfer.end(result);
                    let uploaded = !toast.failed && direction == Direction::Upload;
                    self.show_toast(toast);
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

pub struct FilesDrawer {
    state: DrawerState,
    /// `None` when this build or the host has no file transfer.
    requests: Option<FileRequests>,
    /// Hides the toast unless it is about a failure.
    toast_timer: Task<()>,
    _events: Task<()>,
}

impl FilesDrawer {
    pub fn new(
        bridge: Option<(&dyn FileTransferBridge, FileSession)>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (sender, mut events) = mpsc::unbounded_channel();
        let drawer = Self {
            state: DrawerState::default(),
            requests: bridge.map(|(bridge, session)| bridge.open(session, sender)),
            toast_timer: Task::ready(()),
            _events: cx.spawn(async move |this, cx| {
                while let Some(event) = events.recv().await {
                    let update = this.update(cx, |this, cx| {
                        let ended = matches!(event, FileTransferEvent::Ended { .. });
                        if this.state.apply(event) {
                            this.request(FileTransferRequest::List(this.state.path.clone()));
                        }
                        if ended {
                            this.start_toast_timer(cx);
                        }
                        cx.notify();
                    });
                    if update.is_err() {
                        return;
                    }
                }
            }),
        };
        drawer.request(FileTransferRequest::List(Vec::new()));
        drawer
    }

    fn request(&self, request: FileTransferRequest) {
        if let Some(requests) = &self.requests {
            requests(request);
        }
    }

    fn open_folder(&mut self, path: Vec<String>, cx: &mut Context<Self>) {
        self.state.go_to(path.clone());
        self.request(FileTransferRequest::List(path));
        cx.notify();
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
    pub fn available(&self) -> bool {
        self.requests.is_some()
    }

    /// Uploads files dropped on the window to the open folder.
    pub fn drop_files(&mut self, dropped: &ExternalPaths, cx: &mut Context<Self>) {
        self.upload_all(dropped.paths().to_vec(), self.state.path.clone(), cx);
    }

    fn upload_all(&mut self, files: Vec<PathBuf>, to: Vec<String>, cx: &mut Context<Self>) {
        self.dismiss_toast(cx);
        for from in files {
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
                Ok(Some(files)) => this.upload_all(files, to_folder, cx),
                Ok(None) => {}
                Err(error) => this.fail(error.to_string(), cx),
            });
        })
        .detach();
    }

    fn download(&mut self, name: String, cx: &mut Context<Self>) {
        let mut from = self.state.path.clone();
        from.push(name.clone());
        let folder = dirs::download_dir().unwrap_or_default();
        let picked = cx.prompt_for_new_path(&folder, Some(&name));
        cx.spawn(async move |this, cx| {
            let Ok(picked) = picked.await else { return };
            let _ = this.update(cx, |this, cx| match picked {
                Ok(Some(to)) => {
                    this.dismiss_toast(cx);
                    this.request(FileTransferRequest::Download { from, to });
                }
                Ok(None) => {}
                Err(error) => this.fail(error.to_string(), cx),
            });
        })
        .detach();
    }

    fn fail(&mut self, error: String, cx: &mut Context<Self>) {
        self.state.show_toast(Toast {
            text: error,
            failed: true,
        });
        self.toast_timer = Task::ready(());
        cx.notify();
    }

    fn breadcrumbs(&self, cx: &mut Context<Self>) -> Div {
        let names = std::iter::once("Host").chain(self.state.path.iter().map(String::as_str));
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .children(names.enumerate().map(|(depth, name)| {
                let path = self.state.path[..depth].to_vec();
                let here = depth == self.state.path.len();
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .when(depth > 0, |crumb| crumb.child(ui::muted("/")))
                    .child(
                        div()
                            .id(("crumb", depth))
                            .role(Role::Link)
                            .aria_label(name.to_owned())
                            .tab_index(0)
                            .px_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(rgb(theme::SURFACE))
                            .cursor_pointer()
                            .text_color(rgb(if here { theme::TEXT } else { theme::MUTED }))
                            .hover(|style| style.bg(rgb(theme::RAISED)))
                            .focus_visible(|style| style.border_color(rgb(theme::ACCENT)))
                            .child(name.to_owned())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_folder(path.clone(), cx);
                            })),
                    )
            }))
    }

    fn entries(&self, entries: &[FileEntry], cx: &mut Context<Self>) -> Div {
        div().children(entries.iter().enumerate().map(|(index, entry)| {
            let selected = self.state.selected.as_ref() == Some(&entry.name);
            let clicked = entry.clone();
            row(index == 0)
                .id(("entry", index))
                .role(Role::ListItem)
                .aria_label(entry.name.clone())
                .aria_selected(selected)
                .tab_index(0)
                .cursor_pointer()
                .py_2()
                .when(selected, |row| row.bg(rgb(0x2A2450)))
                .hover(|style| style.bg(rgb(theme::RAISED)))
                .focus_visible(|style| style.bg(rgb(theme::BORDER)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(entry.name.clone()),
                )
                .child(ui::muted(if entry.is_dir {
                    "Folder".into()
                } else {
                    format_bytes(entry.size)
                }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if clicked.is_dir {
                        let mut path = this.state.path.clone();
                        path.push(clicked.name.clone());
                        this.open_folder(path, cx);
                    } else {
                        this.state.selected = Some(clicked.name.clone());
                        cx.notify();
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
                        Some(Ok(())) => ("Done".into(), theme::ONLINE),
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
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let available = self.available();
        let selected = self.state.selected.clone();
        let list = match &self.state.entries {
            _ if !available => ui::muted("File transfer is not available with this host.").p_4(),
            None => ui::muted("Loading…").p_4(),
            Some(Err(error)) => ui::muted(error.clone()).p_4(),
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
            .when(available, |drawer| {
                drawer
                    .drag_over::<ExternalPaths>(|style, _, _, _| {
                        style
                            .bg(rgb(theme::RAISED))
                            .border_color(rgb(theme::ACCENT))
                    })
                    .on_drop(cx.listener(|this, dropped, _, cx| this.drop_files(dropped, cx)))
            })
            .child(div().p_3().child(self.breadcrumbs(cx)))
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
                drawer.child(ui::muted("Drop files here to upload them to this folder.").px_3())
            })
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .p_3()
                    .child(
                        button(
                            "download",
                            "Download",
                            ButtonKind::Secondary,
                            selected.is_some(),
                        )
                        .when_some(selected, |button, name| {
                            button.on_click(cx.listener(move |this, _, _, cx| {
                                this.download(name.clone(), cx);
                            }))
                        }),
                    )
                    .child(
                        button("upload", "Upload", ButtonKind::Primary, available)
                            .when(available, |button| {
                                button.on_click(cx.listener(|this, _, _, cx| this.upload(cx)))
                            }),
                    ),
            )
            .with_animation(
                "slide-in",
                Animation::new(Duration::from_millis(180)).with_easing(ease_out_quint()),
                |drawer, progress| drawer.right(px(-WIDTH * (1. - progress))),
            )
    }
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
    use super::*;

    #[test]
    fn late_listings_are_ignored() {
        let mut state = DrawerState::default();
        state.go_to(vec!["Documents".into()]);
        state.apply(FileTransferEvent::Listed {
            path: vec![],
            entries: Ok(vec![]),
        });
        assert_eq!(state.entries, None);
        state.apply(FileTransferEvent::Listed {
            path: vec!["Documents".into()],
            entries: Err("Access denied".into()),
        });
        assert_eq!(state.entries, Some(Err("Access denied".into())));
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
                destination: "Documents".into(),
            });
        }
        state.apply(FileTransferEvent::Progress {
            id: 1,
            done_bytes: 50,
        });
        assert_eq!(state.transfers[0].fraction(), 0.25);
        assert_eq!(state.transfers[1].fraction(), 0.0);

        let ended = |id, result| FileTransferEvent::Ended { id, result };
        assert!(state.apply(ended(1, Ok(()))));
        assert_eq!(state.transfers[0].fraction(), 1.0);
        assert!(!state.apply(ended(2, Ok(()))));
    }

    #[test]
    fn toasts_tell_how_transfers_ended() {
        let mut state = DrawerState::default();
        let mut end = |id, direction, destination: &str, result: Result<(), &str>| {
            state.apply(FileTransferEvent::Started {
                id,
                name: "a.txt".into(),
                direction,
                total_bytes: 1,
                destination: destination.into(),
            });
            let result = result.map_err(String::from);
            state.apply(FileTransferEvent::Ended { id, result });
            state.toast.clone().unwrap()
        };
        let toast = |text: &str, failed| Toast {
            text: text.into(),
            failed,
        };
        assert_eq!(
            end(1, Direction::Download, "C:/Downloads/a.txt", Ok(())),
            toast("Downloaded to C:/Downloads/a.txt", false)
        );
        assert_eq!(
            end(2, Direction::Upload, "Documents", Ok(())),
            toast("Uploaded a.txt to Documents", false)
        );
        let failure = toast("Could not upload a.txt: it exists", true);
        assert_eq!(
            end(3, Direction::Upload, "Documents", Err("it exists")),
            failure
        );
        assert_eq!(end(4, Direction::Upload, "Documents", Ok(())), failure);
        let newer = toast("Could not download a.txt: gone", true);
        assert_eq!(end(5, Direction::Download, "", Err("gone")), newer);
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

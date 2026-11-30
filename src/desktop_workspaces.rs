use std::{
    error::Error,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
};

use raft_rune::references::{self, Reference};
use raft_rune::workspace::{
    HostedImportReport, WorkspaceAvatar, WorkspaceAvatarChange, WorkspaceProfile,
    import_hosted_workspace,
};
use raft_rune::workspace_directory::export_workspace;
use rune::{Image, SurfaceFit, TextEdit, Tx, text_input};

use super::{
    El, ScrollSpec, State, button, button_face, col, el, ink, label, line, muted, paper, row,
    selected_color, text, type_,
};

pub(super) struct Picker {
    current: Option<PathBuf>,
    recent: Vec<(PathBuf, String)>,
    confirm: Option<WorkspaceConfirmation>,
    profile: Option<ProfileEdit>,
}

#[derive(Default)]
pub(super) enum WorkspaceTransfer {
    #[default]
    Idle,
    Running(&'static str, Receiver<Result<TransferResult, String>>),
    Finished(Result<TransferResult, String>),
}

pub(super) enum TransferResult {
    Exported(PathBuf),
    Imported(HostedImportReport),
}

struct ProfileEdit {
    original: String,
    name: TextEdit,
    avatar: AvatarEdit,
}

enum AvatarEdit {
    Keep,
    Replace(WorkspaceAvatar, Image),
    Remove,
}

struct Selection {
    path: PathBuf,
    create: bool,
}

enum WorkspaceConfirmation {
    Switch(Selection),
    OpenLink {
        choice: Selection,
        reference: String,
        name: String,
        discard_edits: bool,
    },
}

impl State {
    pub(super) fn offer_workspace_for_link(&mut self, input: &str) -> bool {
        let Some((identity, target)) = references::workspace_link_parts(input) else {
            return false;
        };
        if identity.eq_ignore_ascii_case(&self.workspace_identity) {
            return false;
        }
        let Some(directory) = &self.local_workspaces else {
            return false;
        };
        let path = match directory.recent_with_link(identity, target) {
            Ok(Some(path)) => path,
            Ok(None) => return false,
            Err(error) => {
                self.error = Some(format!("Could not search recent workspaces. {error}"));
                return true;
            }
        };
        let discard_edits = self.has_unsaved_switch_edits();
        let name = WorkspaceProfile::name_at(&path);
        self.show_workspace_picker();
        if let Some(picker) = &mut self.workspace_picker {
            picker.confirm = Some(WorkspaceConfirmation::OpenLink {
                choice: Selection {
                    path,
                    create: false,
                },
                reference: input.to_owned(),
                name,
                discard_edits,
            });
            self.error = None;
        }
        true
    }

    pub(super) fn reload_workspace_avatar(&mut self) {
        self.workspace_avatar = self
            .workspace_profile
            .avatar
            .as_deref()
            .map(|bytes| self.images.load_scaled(bytes, 64.0, 2.0));
    }

    pub(super) fn refresh_workspace_profile(&mut self) -> rusqlite::Result<()> {
        let profile = self.db.workspace_profile()?;
        let avatar_changed = profile.avatar != self.workspace_profile.avatar;
        self.workspace_profile = profile;
        if avatar_changed {
            self.reload_workspace_avatar();
        }
        Ok(())
    }

    pub(super) fn show_workspace_picker(&mut self) {
        let Some(directory) = &self.local_workspaces else {
            return;
        };
        let current = self
            .db
            .file_path()
            .and_then(|path| path.canonicalize().ok());
        let result = directory.recent();
        let mut recent = result.as_ref().cloned().unwrap_or_default();
        if let Some(path) = &current
            && !recent.contains(path)
        {
            recent.insert(0, path.clone());
        }
        self.workspace_picker = Some(Picker {
            current,
            recent: recent
                .into_iter()
                .map(|path| {
                    let name = WorkspaceProfile::name_at(&path);
                    (path, name)
                })
                .collect(),
            confirm: None,
            profile: None,
        });
        self.error = result
            .err()
            .map(|error| format!("Could not read recent workspaces. {error}"));
    }

    fn edit_workspace_profile(&mut self, tx: &mut Tx) {
        if let Some(picker) = &mut self.workspace_picker {
            picker.profile = Some(ProfileEdit {
                original: self.workspace_profile.name.clone(),
                name: TextEdit::new(&self.workspace_profile.name),
                avatar: AvatarEdit::Keep,
            });
            self.error = None;
            tx.focus_when_shown("workspace-profile-name", true);
        }
    }

    fn close_workspace_profile(&mut self) {
        if let Some(picker) = &mut self.workspace_picker {
            picker.profile = None;
        }
        self.error = None;
    }

    fn choose_workspace_avatar(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Choose workspace avatar")
            .add_filter("Images", &["png", "jpg", "jpeg", "webp", "gif"])
            .pick_file()
        {
            self.set_workspace_avatar(&path);
        }
    }

    fn set_workspace_avatar(&mut self, path: &Path) {
        let Some(edit) = self
            .workspace_picker
            .as_mut()
            .and_then(|picker| picker.profile.as_mut())
        else {
            return;
        };
        match WorkspaceAvatar::read(path) {
            Ok(avatar) => {
                let preview = self.images.load_scaled(avatar.bytes(), 64.0, 2.0);
                edit.avatar = AvatarEdit::Replace(avatar, preview);
                self.error = None;
            }
            Err(error) => self.error = Some(format!("Could not use the image. {error}")),
        }
    }

    fn save_workspace_profile(&mut self) {
        let Some(edit) = self
            .workspace_picker
            .as_ref()
            .and_then(|picker| picker.profile.as_ref())
        else {
            return;
        };
        let name = (edit.name.text.trim() != edit.original).then_some(edit.name.text.as_str());
        let avatar = match &edit.avatar {
            AvatarEdit::Keep => WorkspaceAvatarChange::Keep,
            AvatarEdit::Replace(image, _) => WorkspaceAvatarChange::Replace(image),
            AvatarEdit::Remove => WorkspaceAvatarChange::Remove,
        };
        match self
            .db
            .update_workspace_profile(self.local_member.id, name, avatar)
            .and_then(|()| self.refresh_workspace_profile())
        {
            Ok(()) => self.close_workspace_profile(),
            Err(error) => {
                self.error = Some(format!("Could not save the workspace profile. {error}"))
            }
        }
    }

    fn choose_workspace_file(&mut self, create: bool) {
        let dialog =
            rfd::FileDialog::new().add_filter("SQLite database", &["sqlite3", "sqlite", "db"]);
        let path = if create {
            dialog
                .set_title("New workspace")
                .set_file_name("New workspace.sqlite3")
                .save_file()
        } else {
            dialog.set_title("Open workspace").pick_file()
        };
        if let Some(path) = path {
            self.request_workspace(Selection { path, create });
        }
    }

    fn choose_workspace_export(&mut self) {
        let destination = rfd::FileDialog::new()
            .set_title("Export workspace")
            .add_filter("SQLite database", &["sqlite3"])
            .set_file_name("Raft workspace copy.sqlite3")
            .save_file();
        if let Some(destination) = destination {
            self.start_workspace_export(destination);
        }
    }

    fn start_workspace_export(&mut self, destination: PathBuf) {
        let Some(source) = self.db.file_path().map(Path::to_path_buf) else {
            self.workspace_transfer =
                WorkspaceTransfer::Finished(Err("This workspace has no database file.".into()));
            return;
        };
        self.start_workspace_transfer("Exporting workspace…", move || {
            export_workspace(&source, &destination)
                .map(TransferResult::Exported)
                .map_err(|error| format!("Could not export workspace. {error}"))
        });
    }

    fn choose_hosted_import(&mut self) {
        let Some(volumes) = rfd::FileDialog::new()
            .set_title("Select every Raft server export ZIP volume")
            .add_filter("Raft export ZIP", &["zip"])
            .pick_files()
        else {
            return;
        };
        let destination = rfd::FileDialog::new()
            .set_title("Save imported workspace")
            .add_filter("SQLite database", &["sqlite3"])
            .set_file_name("Imported Raft workspace.sqlite3")
            .save_file();
        if let Some(destination) = destination {
            self.start_workspace_transfer("Importing Raft archive…", move || {
                import_hosted_workspace(&volumes, &destination)
                    .map(TransferResult::Imported)
                    .map_err(|error| format!("Could not import Raft archive. {error}"))
            });
        }
    }

    fn start_workspace_transfer(
        &mut self,
        status: &'static str,
        run: impl FnOnce() -> Result<TransferResult, String> + Send + 'static,
    ) {
        if matches!(self.workspace_transfer, WorkspaceTransfer::Running(..)) {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        self.workspace_transfer = match std::thread::Builder::new()
            .name("raft-workspace-transfer".into())
            .spawn(move || {
                let _ = sender.send(run());
            }) {
            Ok(_) => WorkspaceTransfer::Running(status, receiver),
            Err(error) => WorkspaceTransfer::Finished(Err(error.to_string())),
        };
    }

    pub(super) fn poll_workspace_transfer(&mut self) -> bool {
        let WorkspaceTransfer::Running(_, result) = &self.workspace_transfer else {
            return false;
        };
        let result = match result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => {
                Err("The workspace transfer ended before completing.".into())
            }
        };
        self.workspace_transfer = WorkspaceTransfer::Finished(result);
        true
    }

    fn request_workspace(&mut self, choice: Selection) {
        if !choice.create
            && let Some(current) = self
                .workspace_picker
                .as_ref()
                .and_then(|picker| picker.current.as_ref())
            && choice.path.canonicalize().ok().as_ref() == Some(current)
        {
            self.workspace_picker = None;
            self.error = None;
            return;
        }
        if self.has_unsaved_switch_edits()
            && let Some(picker) = &mut self.workspace_picker
        {
            picker.confirm = Some(WorkspaceConfirmation::Switch(choice));
            self.error = None;
            return;
        }
        self.switch_workspace(choice);
    }

    fn has_unsaved_switch_edits(&self) -> bool {
        let nonempty = |edit: &rune::TextEdit| !edit.text.trim().is_empty();
        self.message_edit.is_some()
            || !self.pending_quotes.is_empty()
            || self
                .forward
                .as_ref()
                .is_some_and(|forward| nonempty(&forward.note))
            || self
                .task_from_message
                .as_ref()
                .is_some_and(|(_, title)| nonempty(title))
            || self.reminder_draft.is_some()
            || self.agent_profile_edit.is_some()
            || self.runtime_edit.is_some()
            || self
                .profile_edit
                .as_ref()
                .is_some_and(|draft| draft.text != self.local_member.display_name)
            || self.new_section.as_ref().is_some_and(nonempty)
            || self.creating_channel && nonempty(&self.channel_name)
            || nonempty(&self.task_title)
            || self
                .workspace_tasks
                .as_ref()
                .and_then(|tasks| tasks.new_task.as_ref())
                .is_some_and(|task| nonempty(&task.title))
            || self.task_status_panel.as_ref().is_some_and(|panel| {
                panel.edit.is_some()
                    || panel
                        .comment_change
                        .as_ref()
                        .is_some_and(|change| change.draft.is_some())
                    || panel.backlog_reason.as_ref().is_some_and(nonempty)
                    || panel
                        .assignee_edit
                        .as_ref()
                        .is_some_and(|edit| nonempty(&edit.reason))
            })
            || self.channel_edits.iter().any(|(&id, edit)| {
                self.channels.iter().any(|channel| {
                    channel.id == id
                        && (edit.name.text != channel.name
                            || edit.description.text != channel.description)
                })
            })
            || self.has_unsaved_artifact_edit()
    }

    fn confirm_workspace_switch(&mut self, tx: &mut Tx) {
        let confirmation = self
            .workspace_picker
            .as_mut()
            .and_then(|picker| picker.confirm.take());
        match confirmation {
            Some(WorkspaceConfirmation::Switch(choice)) => self.switch_workspace(choice),
            Some(WorkspaceConfirmation::OpenLink {
                choice, reference, ..
            }) => match self.open_new_workspace(choice, Some(&reference)) {
                Ok(Some(target)) => {
                    let warning = self.error.take();
                    self.open_workspace_reference(target, tx);
                    self.error = self.error.take().or(warning);
                }
                Ok(None) => (),
                Err(error) => self.error = Some(format!("Could not open the link. {error}")),
            },
            None => (),
        }
    }

    fn switch_workspace(&mut self, choice: Selection) {
        if let Err(error) = self.open_new_workspace(choice, None) {
            self.error = Some(format!("Could not open the workspace. {error}"));
        }
    }

    fn open_new_workspace(
        &mut self,
        choice: Selection,
        link: Option<&str>,
    ) -> Result<Option<Reference>, Box<dyn Error>> {
        let directory = self
            .local_workspaces
            .clone()
            .ok_or("The workspace directory is unavailable.")?;
        for (channel, target) in self.failed_draft_saves.clone() {
            self.write_workspace_draft(channel, target)
                .map_err(|error| {
                    format!("Could not save a draft in the current workspace. {error}")
                })?;
            self.failed_draft_saves.remove(&(channel, target));
        }
        let (path, db) = directory.open(&choice.path, choice.create)?;
        let reference = link
            .map(|link| -> Result<Reference, Box<dyn Error>> {
                let local = db.local_member()?.id;
                db.resolve_pasted_reference(local, link)?
                    .ok_or("The linked item is no longer available in that workspace.".into())
            })
            .transpose()?;
        let mut next = Self::load(db)?;
        for worker in self.workers.values_mut() {
            worker.stop().map_err(|error| {
                format!("Could not stop a worker in the current workspace. {error}")
            })?;
        }
        next.error = directory
            .remember_switch(self.db.file_path(), &path)
            .err()
            .map(|error| {
                format!("Opened the workspace. Could not record it in recent workspaces. {error}")
            });
        next.local_workspaces = Some(directory);
        next.workspace_transfer = std::mem::take(&mut self.workspace_transfer);
        next.desktop_attention
            .inherit_window(&mut self.desktop_attention);
        next.sidebar_collapsed = self.sidebar_collapsed;
        next.pdf_preview_waker = self.pdf_preview_waker.take();
        std::mem::swap(&mut next.images, &mut self.images);
        next.reload_workspace_avatar();
        *self = next;
        Ok(reference)
    }
}

pub(super) fn switcher(s: &State) -> El {
    if s.local_workspaces.is_some() && s.db.file_path().is_some() {
        let switch = button(
            "workspace-switcher",
            &s.workspace_profile.name,
            State::show_workspace_picker,
        )
        .grow(1.0)
        .min_w(0.0);
        if let Some(avatar) = &s.workspace_avatar {
            return row()
                .items_center()
                .gap(4.0)
                .grow(1.0)
                .min_w(0.0)
                .child(avatar_image(avatar, 24.0))
                .child(switch);
        }
        return switch;
    }
    text("Workspace").font(type_::TITLE).color(ink()).grow(1.0)
}

pub(super) fn view(s: &State, picker: &Picker) -> El {
    let mut content = col()
        .key("local-workspace-picker")
        .gap(12.0)
        .padding(24.0)
        .w_full()
        .h_full()
        .fill(paper());
    content = content.child(
        row()
            .items_center()
            .gap(8.0)
            .child(text("Workspaces").font(type_::TITLE).color(ink()).grow(1.0))
            .child(button("close-workspace-picker", "Back", |s| {
                if s.workspace_picker
                    .as_ref()
                    .is_some_and(|picker| picker.profile.is_some())
                {
                    s.close_workspace_profile();
                    return;
                }
                s.workspace_picker = None;
                s.error = None;
            })),
    );
    if let Some(error) = &s.error {
        content = content.child(label(error.clone(), ink()));
    }
    if let Some(confirmation) = &picker.confirm {
        let (prompt, accept, cancel) = match confirmation {
            WorkspaceConfirmation::Switch(choice) => (
                format!(
                    "Open {} and discard unsaved edits?",
                    WorkspaceProfile::fallback_name(Some(&choice.path))
                ),
                "Switch and discard edits",
                "Keep editing",
            ),
            WorkspaceConfirmation::OpenLink {
                name,
                discard_edits: true,
                ..
            } => (
                format!("Open the link in {name} and discard unsaved edits?"),
                "Switch and discard edits",
                "Keep editing",
            ),
            WorkspaceConfirmation::OpenLink { name, .. } => (
                format!("Switch to {name} to open the link?"),
                "Switch and open",
                "Cancel",
            ),
        };
        return content.child(label(prompt, ink())).child(
            row()
                .gap(8.0)
                .child(
                    button_face("confirm-workspace-switch", accept)
                        .on_press_tx(State::confirm_workspace_switch),
                )
                .child(button("cancel-workspace-switch", cancel, |s| {
                    s.workspace_picker = None;
                    s.error = None;
                })),
        );
    }
    if let Some(edit) = &picker.profile {
        return content.child(profile_view(s, edit));
    }
    content = content.child(
        row()
            .gap(8.0)
            .flex_wrap()
            .child(button("new-local-workspace", "New workspace", |s| {
                s.choose_workspace_file(true)
            }))
            .child(button("open-local-workspace", "Open workspace", |s| {
                s.choose_workspace_file(false)
            }))
            .child(
                button_face("edit-workspace-profile", "Workspace profile")
                    .on_press_tx(State::edit_workspace_profile),
            )
            .child(
                button(
                    "export-local-workspace",
                    "Export SQLite copy",
                    State::choose_workspace_export,
                )
                .disabled(matches!(
                    s.workspace_transfer,
                    WorkspaceTransfer::Running(..)
                )),
            )
            .child(
                button(
                    "import-hosted-workspace",
                    "Import Raft archive",
                    State::choose_hosted_import,
                )
                .disabled(matches!(
                    s.workspace_transfer,
                    WorkspaceTransfer::Running(..)
                )),
            ),
    );
    content = match &s.workspace_transfer {
        WorkspaceTransfer::Idle => content,
        WorkspaceTransfer::Running(status, _) => {
            content.child(label(*status, muted()).key("workspace-transfer-progress"))
        }
        WorkspaceTransfer::Finished(Ok(TransferResult::Exported(path))) => content.child(
            label(format!("Export saved to {}", path.display()), ink())
                .key("workspace-export-saved"),
        ),
        WorkspaceTransfer::Finished(Ok(TransferResult::Imported(report))) => {
            let path = report.path.clone();
            let mut result = col().key("workspace-import-saved").gap(6.0).child(label(
                format!(
                    "Imported {} channels, {} messages, and {} attachments.",
                    report.channels, report.messages, report.attachments
                ),
                ink(),
            ));
            if report.missing_attachments > 0 {
                result = result.child(label(
                    format!(
                        "Attachment files unavailable in the export: {}.",
                        report.missing_attachments
                    ),
                    muted(),
                ));
            }
            result = result.child(row().child(button(
                "open-imported-workspace",
                "Open imported workspace",
                move |s| {
                    s.request_workspace(Selection {
                        path: path.clone(),
                        create: false,
                    });
                },
            )));
            content.child(result)
        }
        WorkspaceTransfer::Finished(Err(error)) => {
            content.child(label(error.clone(), ink()).key("workspace-transfer-error"))
        }
    };
    if !s.workers.is_empty() {
        content = content.child(label(
            "Switching stops workers running in this desktop session.",
            muted(),
        ));
    }
    let mut list = col()
        .gap(8.0)
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default());
    for (index, (path, name)) in picker.recent.iter().enumerate() {
        let selected = Some(path) == picker.current.as_ref();
        let target = path.clone();
        let name = if selected {
            &s.workspace_profile.name
        } else {
            name
        };
        let mut item = button_face(format!("local-workspace-{index}"), name)
            .grow(1.0)
            .min_w(0.0)
            .label(format!("Open {}", path.display()))
            .on_press(move |s: &mut State| {
                s.request_workspace(Selection {
                    path: target.clone(),
                    create: false,
                })
            });
        if selected {
            item = item.fill(selected_color()).disabled(true);
        }
        list = list.child(
            col()
                .gap(4.0)
                .padding(8.0)
                .border(1.0, line())
                .radius(6.0)
                .child(row().child(item))
                .child(label(path.display().to_string(), muted()).truncate()),
        );
    }
    content.child(list)
}

fn avatar_image(image: &Image, size: f32) -> El {
    el().w(size)
        .h(size)
        .radius(6.0)
        .role("img")
        .label("Workspace avatar")
        .pixels_fit(image.pixels(), SurfaceFit::Fit)
}

fn profile_view(s: &State, edit: &ProfileEdit) -> El {
    let avatar = match &edit.avatar {
        AvatarEdit::Keep => s.workspace_avatar.as_ref(),
        AvatarEdit::Replace(_, preview) => Some(preview),
        AvatarEdit::Remove => None,
    };
    let mut avatars = row().items_center().gap(8.0);
    if let Some(image) = avatar {
        avatars = avatars.child(avatar_image(image, 64.0));
    }
    avatars = avatars.child(button(
        "choose-workspace-avatar",
        "Choose avatar",
        State::choose_workspace_avatar,
    ));
    if avatar.is_some() {
        avatars = avatars.child(button("remove-workspace-avatar", "Remove avatar", |s| {
            if let Some(edit) = s
                .workspace_picker
                .as_mut()
                .and_then(|picker| picker.profile.as_mut())
            {
                edit.avatar = AvatarEdit::Remove;
            }
        }));
    }
    let mut profile = col()
        .key("workspace-profile-editor")
        .gap(10.0)
        .child(text("Workspace profile").font(type_::LABEL).color(ink()))
        .child(label("Name", ink()))
        .child(
            text_input(&edit.name, type_::BODY)
                .key("workspace-profile-name")
                .label("Workspace name")
                .single_line()
                .w(320.0)
                .h(36.0)
                .px(8.0)
                .color(ink())
                .border(1.0, line())
                .radius(6.0)
                .on_edit(|s: &mut State| {
                    &mut s
                        .workspace_picker
                        .as_mut()
                        .unwrap()
                        .profile
                        .as_mut()
                        .unwrap()
                        .name
                })
                .on_submit(|s: &mut State, _| s.save_workspace_profile()),
        )
        .child(avatars);
    if let Some(path) = s.db.file_path() {
        profile = profile
            .child(label("Database file", ink()))
            .child(label(path.display().to_string(), muted()));
    }
    profile.child(
        row()
            .gap(8.0)
            .child(button(
                "save-workspace-profile",
                "Save profile",
                State::save_workspace_profile,
            ))
            .child(button(
                "cancel-workspace-profile",
                "Cancel",
                State::close_workspace_profile,
            )),
    )
}

#[cfg(test)]
mod tests {
    use raft_rune::workspace_directory::LocalWorkspaces;
    use rune::{Env, Runtime};

    use super::{Selection, State, WorkspaceTransfer};
    use crate::Workspace;

    #[test]
    fn rune_workspace_export_reports_a_file_reopenable_from_the_picker() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("Original.sqlite3");
        let output = directory.path().join("Export.sqlite3");
        let db = Workspace::open(&source).unwrap();
        let channel = db.channels().unwrap()[0].id;
        db.post_message(channel, None, "Exported history").unwrap();
        let mut state = State::load(db).unwrap();
        state.local_workspaces = Some(LocalWorkspaces::new(
            directory.path().join("registry.sqlite3"),
        ));
        state.show_workspace_picker();
        let mut rt = Runtime::new(
            state,
            crate::view,
            (1000.0, 700.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        rt.poll = Some(State::poll_workspace);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("export-local-workspace").is_some());
        rt.update(|s, _| s.start_workspace_export(output.clone()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while matches!(rt.state.workspace_transfer, WorkspaceTransfer::Running(..))
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
            rt.frame(1.0 / 60.0);
        }
        assert!(
            rt.find("workspace-export-saved").is_some(),
            "{:?}",
            rt.find("workspace-transfer-error")
        );
        assert_eq!(rt.state.db.file_path(), Some(source.as_path()));
        rt.update(|s, _| {
            s.request_workspace(Selection {
                path: output.clone(),
                create: false,
            })
        });
        assert!(rt.state.workspace_picker.is_none());
        assert_eq!(rt.state.messages[0].body, "Exported history");
    }

    #[test]
    fn rune_opens_a_task_link_in_the_matching_recent_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("First.sqlite3");
        let second = directory.path().join("Second.sqlite3");
        let registry = LocalWorkspaces::new(directory.path().join("recent.sqlite3"));
        let current = Workspace::open(&first).unwrap();
        let remote = Workspace::open(&second).unwrap();
        let channel = remote.create_channel("Review").unwrap();
        assert_eq!(current.create_channel("Review").unwrap(), channel);
        let task = remote
            .create_task(channel, "Remote release checklist")
            .unwrap();
        assert_eq!(
            current
                .create_task(channel, "Local task with the same ID")
                .unwrap(),
            task
        );
        remote.update_channel(channel, "Delivery", "").unwrap();
        let identity = remote.artifact_workspace_id().unwrap();
        let link = raft_rune::references::workspace_task_link(&identity, channel, task);
        registry.remember_switch(Some(&second), &first).unwrap();
        let mut state = State::load(current).unwrap();
        state.local_workspaces = Some(registry);
        let mut rt = Runtime::new(
            state,
            crate::view,
            (1050.0, 760.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        rt.update(|s, tx| s.open_message_link(&link, tx));
        rt.frame(1.0 / 60.0);
        assert_ne!(rt.state.workspace_identity, identity);
        let (x, y) = rt.find("confirm-workspace-switch").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.workspace_identity, identity);
        let panel = rt.state.task_status_panel.as_ref().unwrap();
        assert_eq!((panel.channel, panel.id), (channel, task));
        assert!(
            rt.state
                .tasks
                .iter()
                .any(|task| task.title == "Remote release checklist")
        );
    }

    #[test]
    fn rune_opens_a_pinned_artifact_in_the_matching_recent_workspace() {
        use raft_rune::artifacts::{
            ArtifactFileData, ArtifactPublication, ArtifactReference, ArtifactTarget,
        };

        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("First.sqlite3");
        let second = directory.path().join("Second.sqlite3");
        let registry = LocalWorkspaces::new(directory.path().join("recent.sqlite3"));
        let current = Workspace::open(&first).unwrap();
        let remote = Workspace::open(&second).unwrap();
        let publish = |db: &Workspace, target, title: &str, body: &str| {
            db.publish_artifact(
                db.local_member().unwrap().id,
                ArtifactPublication {
                    target,
                    title: Some(title),
                    description: None,
                    entry: None,
                    note: "",
                    label: "",
                    files: &[ArtifactFileData {
                        path: "report.md".into(),
                        bytes: body.as_bytes().to_vec(),
                    }],
                    delete: &[],
                },
            )
            .unwrap()
            .0
        };
        let create = ArtifactTarget::Create(remote.channels().unwrap()[0].id);
        let id = publish(&remote, create, "Remote report", "First version");
        assert_eq!(publish(&current, create, "Local report", "Collision"), id);
        publish(
            &remote,
            ArtifactTarget::Revise { id, base: 1 },
            "Remote report",
            "Second version",
        );
        let identity = remote.artifact_workspace_id().unwrap();
        let link = |revision| {
            super::references::workspace_artifact_link(
                &identity,
                ArtifactReference { id, revision },
            )
        };
        registry.remember_switch(Some(&second), &first).unwrap();
        let mut state = State::load(current).unwrap();
        state.local_workspaces = Some(registry);
        let mut rt = Runtime::new(
            state,
            crate::view,
            (1050.0, 760.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        rt.update(|s, tx| s.open_message_link(&link(Some(3)), tx));
        assert!(rt.state.workspace_picker.is_none());
        rt.update(|s, tx| s.open_message_link(&link(Some(1)), tx));
        rt.frame(1.0 / 60.0);
        assert_ne!(rt.state.workspace_identity, identity);
        let (x, y) = rt.find("confirm-workspace-switch").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.workspace_identity, identity);
        let opened = || rt.state.artifacts_page.as_ref().unwrap().history_revision();
        assert_eq!(opened(), Some((id, 1)));
        rt.update(|s, tx| s.open_message_link(&link(None), tx));
        assert_eq!(
            rt.state.artifacts_page.as_ref().unwrap().history_revision(),
            Some((id, 2))
        );
    }

    #[test]
    fn rune_opens_a_scoped_link_in_the_recent_workspace_after_confirmation() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("First.sqlite3");
        let second = directory.path().join("Second.sqlite3");
        let registry = LocalWorkspaces::new(directory.path().join("recent.sqlite3"));
        let db = Workspace::open(&first).unwrap();
        let remote = Workspace::open(&second).unwrap();
        let channel = db.channels().unwrap()[0].id;
        let root = remote.post_message(channel, None, "Remote thread").unwrap();
        let reply = remote
            .post_message(channel, Some(root), "Remote reply")
            .unwrap();
        let collision = db
            .post_message(channel, None, "Local collision parent")
            .unwrap();
        assert_eq!(
            db.post_message(channel, Some(collision), "Local collision")
                .unwrap(),
            reply
        );
        let identity = remote.artifact_workspace_id().unwrap();
        let link = raft_rune::references::workspace_message_link(&identity, channel, reply);
        let stale = remote
            .post_message(channel, None, "Remove before switching")
            .unwrap();
        let stale_link = raft_rune::references::workspace_message_link(&identity, channel, stale);
        registry.remember_switch(Some(&second), &first).unwrap();
        let mut state = State::load(db).unwrap();
        state.local_workspaces = Some(registry.clone());
        state.task_title.replace_text("Unsaved title");
        let mut rt = Runtime::new(
            state,
            crate::view,
            (1050.0, 760.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            for _ in 0..24 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        rt.update(|s, tx| s.open_message_link(&stale_link, tx));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("confirm-workspace-switch").is_some());
        remote.delete_message(channel, stale).unwrap();
        press(&mut rt, "confirm-workspace-switch");
        assert_ne!(rt.state.workspace_identity, identity);
        assert_eq!(rt.state.task_title.text, "Unsaved title");
        assert!(
            rt.state
                .error
                .as_deref()
                .is_some_and(|error| error.contains("no longer available"))
        );
        press(&mut rt, "close-workspace-picker");
        rt.update(|s, tx| s.open_scoped_search(None, None, tx));
        rt.frame(1.0 / 60.0);
        rt.ime(rune::Ime::Commit(link.clone()));
        press(&mut rt, "open-copied-raft-link");
        assert!(rt.find("confirm-workspace-switch").is_some());
        assert_ne!(rt.state.workspace_identity, identity);
        assert!(
            rt.elements()
                .iter()
                .any(|element| element.text.as_deref() == Some("Switch and discard edits"))
        );
        press(&mut rt, "cancel-workspace-switch");
        assert_eq!(rt.state.task_title.text, "Unsaved title");
        assert_eq!(rt.state.search.as_ref().unwrap().query.text, link);
        press(&mut rt, "open-copied-raft-link");
        press(&mut rt, "confirm-workspace-switch");
        assert_eq!(rt.state.workspace_identity, identity);
        assert_eq!(rt.state.thread, Some(root));
        assert_eq!(rt.state.replies.last().unwrap().body, "Remote reply");
        assert!(rt.find(&format!("post-false-{reply}")).is_some());
        assert_eq!(registry.active().unwrap().file_name(), second.file_name());
    }

    #[test]
    fn rune_switches_local_workspaces_and_recovers_the_previous_draft() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("First.sqlite3");
        let second = directory.path().join("Second.sqlite3");
        let unrelated = directory.path().join("Unrelated.sqlite3");
        let registry = LocalWorkspaces::new(directory.path().join("recent.sqlite3"));
        let db = Workspace::open(&first).unwrap();
        let channel = db.create_channel("first-only").unwrap();
        db.post_message(channel, None, "First workspace history")
            .unwrap();
        let mut state = State::load(db).unwrap();
        state.local_workspaces = Some(registry.clone());
        let mut rt = Runtime::new(
            state,
            crate::view,
            (1000.0, 700.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            rt.frame(0.0);
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, &format!("channel-{channel}"));
        assert_eq!(rt.state.active, channel);
        let blocked = rusqlite::Connection::open(&first).unwrap();
        blocked.execute_batch("BEGIN IMMEDIATE").unwrap();
        rt.update(|s, _| {
            s.draft_mut(None)
                .replace_text("Draft while the database was busy");
            s.persist_draft(channel, None);
        });
        assert_eq!(rt.state.failed_draft_saves.len(), 1);
        blocked.execute_batch("ROLLBACK").unwrap();
        let foreign = rusqlite::Connection::open(&unrelated).unwrap();
        foreign
            .execute_batch(
                "CREATE TABLE sentinel(value TEXT); INSERT INTO sentinel VALUES ('private')",
            )
            .unwrap();
        press(&mut rt, "workspace-switcher");
        rt.update(|s, _| {
            s.request_workspace(Selection {
                path: unrelated.clone(),
                create: false,
            })
        });
        assert!(rt.find("local-workspace-picker").is_some());
        assert!(
            rt.state
                .error
                .as_deref()
                .unwrap()
                .contains("existing Raft workspace")
        );
        assert!(
            rt.state
                .channels
                .iter()
                .any(|channel| channel.name == "first-only")
        );
        let tables: i64 = foreign
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE type = 'table'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 1);
        press(&mut rt, "close-workspace-picker");
        press(&mut rt, "show-profile");
        rt.update(|s, _| {
            s.profile_edit
                .as_mut()
                .unwrap()
                .replace_text("Unsaved profile name");
            s.observe_navigation();
        });
        let create_second = |rt: &mut Runtime<State>| {
            rt.update(|s, _| {
                s.request_workspace(Selection {
                    path: second.clone(),
                    create: true,
                })
            });
        };
        press(&mut rt, "workspace-switcher");
        create_second(&mut rt);
        assert!(!second.exists());
        press(&mut rt, "cancel-workspace-switch");
        assert_eq!(
            rt.state.profile_edit.as_ref().unwrap().text,
            "Unsaved profile name"
        );

        press(&mut rt, "workspace-switcher");
        create_second(&mut rt);
        press(&mut rt, "confirm-workspace-switch");
        assert_eq!(rt.state.channels.len(), 1);
        assert!(rt.state.db.drafts().unwrap().is_empty());
        assert_eq!(registry.active().unwrap(), second.canonicalize().unwrap());
        assert!(registry.open(&second, true).is_err());
        press(&mut rt, "navigate-back");
        assert!(rt.state.profile_edit.is_none());
        assert!(rt.find(&format!("message-{}", rt.state.active)).is_some());

        press(&mut rt, "workspace-switcher");
        press(&mut rt, "edit-workspace-profile");
        let icon = directory.path().join("icon.png");
        image::RgbaImage::from_pixel(32, 32, image::Rgba([51, 102, 153, 255]))
            .save(&icon)
            .unwrap();
        rt.update(|s, _| {
            s.workspace_picker
                .as_mut()
                .unwrap()
                .profile
                .as_mut()
                .unwrap()
                .name
                .replace_text("Planning");
            s.set_workspace_avatar(&icon);
        });
        press(&mut rt, "save-workspace-profile");
        assert_eq!(rt.state.workspace_profile.name, "Planning");
        assert!(rt.state.workspace_profile.avatar.is_some());
        press(&mut rt, "local-workspace-1");
        assert_eq!(registry.active().unwrap(), first.canonicalize().unwrap());
        assert_eq!(rt.state.workspace_profile.name, "First");
        assert!(rt.state.workspace_profile.avatar.is_none());
        let reopened = Workspace::open(&second)
            .unwrap()
            .workspace_profile()
            .unwrap();
        assert_eq!(reopened.name, "Planning");
        assert!(reopened.avatar.is_some());
        assert_eq!(
            rt.state.db.drafts().unwrap()[0].body,
            "Draft while the database was busy"
        );
        for _ in 0..18 {
            rt.frame(1.0 / 60.0);
        }
        press(&mut rt, &format!("channel-{channel}"));
        assert_eq!(rt.state.messages[0].body, "First workspace history");
        assert_eq!(
            rt.state.drafts[&(channel, None)].text,
            "Draft while the database was busy"
        );
    }
}

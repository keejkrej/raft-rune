#![forbid(unsafe_code)]
#![cfg_attr(
    all(target_os = "windows", not(debug_assertions), not(test)),
    windows_subsystem = "windows"
)]

mod composer_format;
mod desktop_artifacts;
mod desktop_attachment_preview;
mod desktop_attention;
mod desktop_computers;
mod desktop_forward_bundles;
mod desktop_members;
mod desktop_navigation;
mod desktop_quotes;
mod desktop_shortcuts;
mod desktop_theme;
mod desktop_thread_outline;
mod desktop_workspaces;
mod rich_composer;

use composer_format::Format;
use desktop_attachment_preview::{FilePreview, PostedPreview};
use desktop_theme::{ink, line, muted, paper, selected_color, sidebar_color};
use raft_rune::agent_runtime::{ManagedWorker, RuntimeConfig, WorkerLease, worker_log_tail};
use raft_rune::artifacts::{Artifact, ArtifactNotice, ArtifactReference};

use raft_rune::references::{self, QueryKind, Reference, ReferenceQuery, query_at};
use raft_rune::reminders::{
    self, CalendarRepeat, Reminder, ReminderAnchor, ReminderChange, ReminderEvent, Repeat,
};
use raft_rune::workspace_directory::LocalWorkspaces;
use raft_rune::{open_workspace, save_attachment_to, workspace, workspace_path};

use rune::{
    AppSpec, Color, Cx, El, Image, ImageCache, ImageLimits, ScrollSpec, SurfaceFit, TextEdit, Tx,
    col, el, row, text, text_input, tok::type_,
};
use rune_kit::{Markdown, MarkdownStyle};
use std::path::PathBuf;
use workspace::{
    ATTACHMENT_COUNT, ATTACHMENT_TOTAL, AgentIdentity, AppearanceMode, Channel, ChannelFile,
    ChannelFileCursor, ChannelFilePage, ChannelMember, Draft, DraftAttachment, DraftTarget,
    ForwardDestination, HistorySlice, HumanAccount, InboxMention, Member, MentionTarget, Message,
    MessagePage, MessagePreview, MessageSearch, MessageSearchPage, MessageTextSize,
    NotificationLevel, PendingAttachment, QUICK_REACTIONS, SearchDates, SearchSort, SidebarSection,
    TASK_STATUSES, Task, TaskAssignment, TaskComment, TaskFollow, TaskRevision, TaskStatusChange,
    ThreadFollow, UnreadConversation, Workspace, WorkspaceTheme, task_status_label,
};

const SEARCH_PAGE_SIZE: u32 = 40;
const HISTORY_PAGE_SIZE: usize = 60;
const CHANNEL_FILES_PAGE_SIZE: usize = 50;
const MODIFIER_ENTER: &str = if cfg!(target_os = "macos") {
    "Command+Enter"
} else {
    "Ctrl+Enter"
};

enum ComposerEnter {
    Newline,
    Send { as_task: bool },
    Ignore,
}

fn composer_enter(
    event: &rune::KeyEvent,
    tx: &Tx,
    send_with_modifier: bool,
    allows_task: bool,
) -> Option<ComposerEnter> {
    if event.key != rune::Key::Enter {
        return None;
    }
    let modified = event.mods.cmd || event.mods.ctrl;
    let as_task = !event.mods.alt && allows_task && modified && event.mods.shift;
    if !as_task && (event.mods.alt || event.mods.shift || send_with_modifier && !modified) {
        return Some(ComposerEnter::Newline);
    }
    Some(if tx.key_repeat() {
        ComposerEnter::Ignore
    } else {
        ComposerEnter::Send { as_task }
    })
}

#[derive(Default)]
struct ChannelSearch {
    query: TextEdit,
    submitted: Option<String>,
    hits: Option<Vec<MessagePreview>>,
    result_limit: u32,
    has_more: bool,
    channel: Option<i64>,
    thread: Option<i64>,
    sender: Option<i64>,
    sort: SearchSort,
    picker: Option<SearchPicker>,
    dates: SearchDates,
    after: TextEdit,
    before: TextEdit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchPicker {
    Channel,
    Sender,
    Dates,
}

impl ChannelSearch {
    fn results(
        &self,
        db: &Workspace,
        member: i64,
        query: &str,
        limit: u32,
    ) -> rusqlite::Result<MessageSearchPage> {
        db.search_messages_filtered(&MessageSearch {
            member,
            query,
            channel: self.channel,
            sender: self.sender,
            thread: self.thread,
            sort: self.sort,
            limit,
            dates: &self.dates,
            offset: 0,
            cursor: None,
        })
    }

    fn set_results(&mut self, page: MessageSearchPage) {
        self.hits = Some(page.hits);
        self.has_more = page.has_more;
    }
}

struct ChannelDetailsEdit {
    name: TextEdit,
    description: TextEdit,
}

struct ChannelFiles {
    files: Vec<ChannelFile>,
    artifacts: Vec<Artifact>,
    next: Option<ChannelFileCursor>,
    query: TextEdit,
    preview: Option<(i64, FilePreview)>,
}

impl ChannelFiles {
    fn replace_files(&mut self, page: ChannelFilePage, artifacts: Vec<Artifact>) {
        if self
            .preview
            .as_ref()
            .is_some_and(|(id, _)| !page.files.iter().any(|file| file.attachment.id == *id))
        {
            self.preview = None;
        }
        self.files = page.files;
        self.next = page.next;
        self.artifacts = artifacts;
    }
}

struct MessageEdit {
    id: i64,
    in_timeline: bool,
    original: String,
    draft: TextEdit,
    preview: bool,
    conflict: Option<String>,
    error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ComposerField {
    Draft(i64, Option<i64>),
    Edit(i64),
    TaskComment(i64, i64),
    TaskCommentEdit(i64),
    Forward(i64, bool),
    ArtifactComment(i64),
    ArtifactReviewSummary(i64, i64),
}

struct ComposerLink {
    field: ComposerField,
    input: String,
    range: (usize, usize),
    source: String,
    url: TextEdit,
    error: Option<String>,
}

struct ReferenceNavigation {
    editor: ComposerField,
    query: ReferenceQuery,
    selected: Option<usize>,
}

enum ReferenceSuggestion<'a> {
    Agent(&'a AgentIdentity),
    Channel(&'a Channel),
    Task(&'a Task),
    Artifact(Artifact),
}

impl ReferenceSuggestion<'_> {
    fn value(&self) -> String {
        match self {
            Self::Agent(agent) => format!("@{}", agent.handle),
            Self::Channel(channel) => channel.reference(),
            Self::Task(task) => format!("#{}", task.id),
            Self::Artifact(artifact) => ArtifactReference {
                id: artifact.id,
                revision: None,
            }
            .to_string(),
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Agent(agent) => format!("{}  @{}", agent.member.display_name, agent.handle),
            Self::Channel(channel) if channel.archived => {
                format!("{} (archived)", channel.reference())
            }
            Self::Channel(channel) => channel.reference(),
            Self::Task(task) => format!("#{}  {}", task.id, task.title),
            Self::Artifact(artifact) => format!("{}  {}", artifact.id, artifact.title),
        }
    }

    fn key(&self) -> String {
        match self {
            Self::Agent(agent) => format!("mention-agent-{}", agent.member.id),
            Self::Channel(channel) => format!("suggest-channel-{}", channel.id),
            Self::Task(task) => format!("suggest-task-{}", task.id),
            Self::Artifact(artifact) => format!("suggest-artifact-{}", artifact.id),
        }
    }
}

struct ForwardMessage {
    id: i64,
    in_timeline: bool,
    targets: Vec<ForwardDestination>,
    note: TextEdit,
    bundle: Option<desktop_forward_bundles::ForwardSelection>,
}

struct TaskStatusPanel {
    id: i64,
    channel: i64,
    history: Vec<TaskStatusChange>,
    revisions: Option<Vec<TaskRevision>>,
    backlog_reason: Option<TextEdit>,
    edit: Option<TaskEdit>,
    comments: Vec<TaskComment>,
    comment_search: Option<TaskCommentSearch>,
    comment_change: Option<TaskCommentChange>,
    assignee_edit: Option<TaskAssigneeEdit>,
    delete_revision: Option<i64>,
}

struct TaskCommentChange {
    id: i64,
    original: String,
    draft: Option<TextEdit>,
    error: Option<String>,
}

struct TaskAssigneeEdit {
    expected_assignee: Option<i64>,
    expected_revision: i64,
    reason: TextEdit,
    error: Option<String>,
}

#[derive(Default)]
struct TaskCommentSearch {
    query: TextEdit,
    submitted: Option<String>,
    hits: Vec<TaskComment>,
}

struct TaskEdit {
    original_title: String,
    original_description: String,
    title: TextEdit,
    description: TextEdit,
    error: Option<String>,
}

struct WorkspaceTasks {
    tasks: Vec<Task>,
    query: TextEdit,
    status: Option<&'static str>,
    mine: bool,
    collapsed_columns: std::collections::HashSet<&'static str>,
    drop_target: Option<&'static str>,
    new_task: Option<NewTask>,
}

struct NewTask {
    channel: i64,
    title: TextEdit,
}

struct AgentRuntimeEdit {
    member: i64,
    runtime_kind: String,
    model: TextEdit,
    program: TextEdit,
    arguments: TextEdit,
    directory: TextEdit,
    wake_on_direct: bool,
    wake_on_mention: bool,
    wake_on_assignment: bool,
    wake_on_thread_reply: bool,
    wake_on_task_comment: bool,
    wake_on_reminder: bool,
    wake_on_artifact: bool,
    log: Option<String>,
}

#[derive(Default)]
struct AgentProfileEdit {
    original: Option<AgentIdentity>,
    handle: TextEdit,
    name: TextEdit,
    description: TextEdit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InboxView {
    Unread,
    Mentions,
    Threads,
    Tasks,
    Reminders,
}

struct ReminderDraft {
    title: TextEdit,
    minutes: TextEdit,
    repeat_minutes: TextEdit,
    calendar: bool,
    calendar_rule: TextEdit,
    calendar_zone: TextEdit,
    anchor: Option<ReminderAnchor>,
    original: Option<Reminder>,
}

impl ReminderDraft {
    fn timing(&self, now: i64) -> Result<(i64, Option<Repeat>), &'static str> {
        let repeat = if self.calendar {
            Some(Repeat::Calendar(CalendarRepeat::parse(
                &self.calendar_rule.text,
                &self.calendar_zone.text,
            )?))
        } else if self.repeat_minutes.text.trim().is_empty() {
            None
        } else {
            let interval = self.repeat_minutes.text.trim();
            let seconds = if let Some(seconds) = interval.strip_suffix('s') {
                seconds.parse::<i64>().ok()
            } else {
                interval
                    .parse::<i64>()
                    .ok()
                    .and_then(|minutes| minutes.checked_mul(60))
            };
            Some(Repeat::Interval(
                seconds
                    .filter(|seconds| *seconds > 0)
                    .ok_or("Enter a positive repeat interval in minutes or use s for seconds.")?,
            ))
        };
        let delay = self.minutes.text.trim();
        let due = if (!self.calendar || self.original.is_some()) && !delay.is_empty() {
            delay
                .parse::<i64>()
                .ok()
                .and_then(|minutes| minutes.checked_mul(60))
                .and_then(|seconds| reminders::due_after(seconds, now).ok())
                .ok_or("Enter a positive delay in minutes.")?
        } else if let Some(original) = &self.original {
            match &repeat {
                Some(rule) if repeat != original.repeat => rule
                    .next_after(now)
                    .ok_or("Choose a repeat rule with a future occurrence.")?,
                _ => original.due_at,
            }
        } else if self.calendar {
            repeat
                .as_ref()
                .and_then(|rule| rule.next_after(now))
                .ok_or("Choose a calendar rule with a future occurrence.")?
        } else {
            return Err("Enter a positive delay in minutes.");
        };
        if repeat
            .as_ref()
            .is_some_and(|rule| rule.next_after(due).is_none())
        {
            return Err("Choose a repeat rule that can continue after the reminder time.");
        }
        Ok((due, repeat))
    }
}

type DraftAttachmentMap = std::collections::HashMap<(i64, DraftTarget), Vec<DraftAttachment>>;

fn draft_attachment_map(drafts: &[Draft]) -> DraftAttachmentMap {
    drafts
        .iter()
        .filter(|draft| !draft.files.is_empty())
        .map(|draft| ((draft.channel_id, draft.target()), draft.files.clone()))
        .collect()
}

struct State {
    db: Workspace,
    data_version: i64,
    next_workspace_poll: f64,
    local_member: Member,
    local_workspaces: Option<LocalWorkspaces>,
    workspace_picker: Option<desktop_workspaces::Picker>,
    workspace_transfer: desktop_workspaces::WorkspaceTransfer,
    desktop_attention: desktop_attention::DesktopAttention,
    notification_level: NotificationLevel,
    channel_notification_levels: std::collections::HashMap<i64, NotificationLevel>,
    notification_pause_until: Option<i64>,
    unread_mentions: (Option<i64>, Option<i64>),
    navigation: desktop_navigation::Navigation,
    sidebar_collapsed: bool,
    showing_shortcuts: bool,
    workspace_profile: workspace::WorkspaceProfile,
    workspace_identity: String,
    workspace_avatar: Option<Image>,
    send_with_modifier: bool,
    appearance_mode: AppearanceMode,
    workspace_theme: WorkspaceTheme,
    message_text_size: MessageTextSize,
    window_appearance: Option<AppearanceMode>,
    unread: Vec<UnreadConversation>,
    muted_channels: std::collections::HashSet<i64>,
    followed_threads: Vec<ThreadFollow>,
    followed_tasks: Vec<TaskFollow>,
    reminders: Vec<Reminder>,
    attachment_artifacts: std::collections::HashMap<i64, i64>,
    artifact_notices: Vec<ArtifactNotice>,
    show_finished_reminders: bool,
    reminder_history: Option<(i64, Vec<ReminderEvent>)>,
    reminder_draft: Option<ReminderDraft>,
    humans: Vec<HumanAccount>,
    agents: Vec<AgentIdentity>,
    agent_profile_edit: Option<AgentProfileEdit>,
    runtime_edit: Option<AgentRuntimeEdit>,
    workers: std::collections::HashMap<i64, ManagedWorker>,
    worker_status: std::collections::HashMap<i64, String>,
    api_server: Option<raft_rune::server_interop::RaftHttpServer>,
    created_api_token: Option<String>,
    #[cfg(test)]
    test_worker_cli: Option<PathBuf>,
    profile_edit: Option<TextEdit>,
    members_page: Option<desktop_members::MembersPage>,
    computer_page: Option<desktop_computers::ComputerPage>,
    channels: Vec<Channel>,
    sidebar_sections: Vec<SidebarSection>,
    new_section: Option<TextEdit>,
    active: i64,
    messages: Vec<Message>,
    channel_history: HistoryPosition,
    thread: Option<i64>,
    thread_root: Option<Message>,
    replies: Vec<Message>,
    thread_history: HistoryPosition,
    thread_outline_available: bool,
    thread_outline: Option<desktop_thread_outline::Outline>,
    tasks: Vec<Task>,
    showing_tasks: bool,
    showing_channel_details: bool,
    channel_files: Option<ChannelFiles>,
    attachment_preview: Option<PostedPreview>,
    images: ImageCache,
    pdf_preview_waker: Option<rune::Waker>,
    channel_action: Option<ChannelAction>,
    channel_edits: std::collections::HashMap<i64, ChannelDetailsEdit>,
    announcement_picker: Option<(i64, Vec<Artifact>)>,
    channel_members_panel: Option<(i64, Vec<ChannelMember>)>,
    task_title: TextEdit,
    task_status_panel: Option<TaskStatusPanel>,
    task_comment_drafts: std::collections::HashMap<i64, TextEdit>,
    workspace_tasks: Option<WorkspaceTasks>,
    artifacts_page: Option<desktop_artifacts::ArtifactsPage>,
    show_task_board: bool,
    drafts: std::collections::HashMap<(i64, Option<i64>), TextEdit>,
    composer_previews: std::collections::HashSet<(i64, Option<i64>)>,
    pending_quotes: std::collections::HashMap<(i64, Option<i64>), desktop_quotes::PendingQuote>,
    composer_link: Option<ComposerLink>,
    pending_files: DraftAttachmentMap,
    failed_draft_saves: std::collections::HashSet<(i64, DraftTarget)>,
    task_composers: std::collections::HashSet<i64>,
    draft_list: Option<Vec<Draft>>,
    saved_list: Option<Vec<MessagePreview>>,
    showing_inbox: bool,
    inbox_view: InboxView,
    inbox_mentions: Vec<InboxMention>,
    mention_limit: u32,
    channel_name: TextEdit,
    creating_channel: bool,
    creating_private_channel: bool,
    search: Option<ChannelSearch>,
    message_edit: Option<MessageEdit>,
    reference_navigation: Option<ReferenceNavigation>,
    pending_delete: Option<(i64, bool)>,
    reaction_picker: Option<(i64, bool)>,
    forward: Option<ForwardMessage>,
    forward_selection: Option<desktop_forward_bundles::ForwardSelection>,
    task_from_message: Option<(i64, TextEdit)>,
    error: Option<String>,
}

#[derive(Default)]
struct HistoryPosition {
    slice: HistorySlice,
    has_older: bool,
    has_newer: bool,
}

struct LoadedHistory {
    channel: (HistorySlice, MessagePage),
    thread: Option<(Message, HistorySlice, MessagePage)>,
}

#[derive(Clone, Copy)]
enum HistoryDirection {
    Older,
    Newer,
    Latest,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChannelAction {
    Archive,
    Delete,
}

impl State {
    fn load(db: Workspace) -> rusqlite::Result<Self> {
        let data_version = db.data_version()?;
        let active_member = db.active_human_id()?;
        let local_member = db.member_by_id(active_member)?;
        let channels = db.channels_as(local_member.id)?;
        let sidebar_sections = db.sidebar_sections()?;
        let humans = db.human_accounts()?;
        let workspace_profile = db.workspace_profile()?;
        let workspace_identity = db.artifact_workspace_id()?;
        let send_with_modifier = db.send_with_modifier()?;
        let notification_level = db.notification_level()?;
        let notification_pause_until = db.notification_pause_until()?;
        let channel_notification_levels = db.channel_notification_levels()?;
        let unread_mentions = db.unread_mention_watermarks(local_member.id)?;
        let unread = db.unread_conversations(local_member.id)?;
        let muted_channels = db.muted_channels(local_member.id)?;
        let followed_threads = db.followed_threads(local_member.id)?;
        let followed_tasks = db.followed_tasks(local_member.id)?;
        db.fire_due_workspace_reminders(reminders::now())?;
        let reminders = db.reminders(local_member.id, false)?;
        let artifact_notices = db.unread_artifact_notices(local_member.id)?;
        let attachment_artifacts = db.attachment_artifacts(local_member.id)?;
        let agents = db.agent_identities()?;
        let active = channels
            .iter()
            .find(|channel| channel.name.eq_ignore_ascii_case("general"))
            .or_else(|| channels.iter().min_by_key(|channel| channel.id))
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?
            .id;
        let page = db.history_page(active, None, HistorySlice::Latest, HISTORY_PAGE_SIZE)?;
        let channel_history = HistoryPosition {
            has_older: page.has_older,
            has_newer: page.has_newer,
            ..Default::default()
        };
        let tasks = db.tasks(active)?;
        let stored_drafts = db.drafts()?;
        let pending_files = draft_attachment_map(&stored_drafts);
        let mut drafts = std::collections::HashMap::new();
        let mut task_comment_drafts = std::collections::HashMap::new();
        for draft in stored_drafts {
            match draft.target() {
                DraftTarget::Conversation(parent) => {
                    drafts.insert((draft.channel_id, parent), TextEdit::new(draft.body));
                }
                DraftTarget::Task(task) => {
                    task_comment_drafts.insert(task, TextEdit::new(draft.body));
                }
            }
        }
        let appearance_mode = db.appearance_mode()?;
        let workspace_theme = db.workspace_theme()?;
        let message_text_size = db.message_text_size()?;
        let mut state = Self {
            db,
            data_version,
            next_workspace_poll: 0.0,
            local_member,
            local_workspaces: None,
            workspace_picker: None,
            workspace_transfer: desktop_workspaces::WorkspaceTransfer::default(),
            desktop_attention: desktop_attention::DesktopAttention::default(),
            notification_level,
            channel_notification_levels,
            notification_pause_until,
            unread_mentions,
            navigation: desktop_navigation::Navigation::new(active),
            sidebar_collapsed: false,
            showing_shortcuts: false,
            workspace_profile,
            workspace_identity,
            workspace_avatar: None,
            send_with_modifier,
            appearance_mode,
            workspace_theme,
            message_text_size,
            window_appearance: None,
            unread,
            muted_channels,
            followed_threads,
            followed_tasks,
            reminders,
            artifact_notices,
            attachment_artifacts,
            reminder_draft: None,
            show_finished_reminders: false,
            reminder_history: None,
            humans,
            agents,
            agent_profile_edit: None,
            runtime_edit: None,
            workers: Default::default(),
            worker_status: Default::default(),
            api_server: None,
            created_api_token: None,
            #[cfg(test)]
            test_worker_cli: None,
            profile_edit: None,
            members_page: None,
            computer_page: None,
            channels,
            sidebar_sections,
            new_section: None,
            active,
            messages: page.messages,
            channel_history,
            thread: None,
            thread_root: None,
            replies: Vec::new(),
            thread_history: HistoryPosition::default(),
            thread_outline_available: false,
            thread_outline: None,
            tasks,
            showing_tasks: false,
            showing_channel_details: false,
            channel_files: None,
            attachment_preview: None,
            images: ImageCache::new(std::sync::Arc::new(|| {})),
            pdf_preview_waker: None,
            channel_action: None,
            channel_edits: Default::default(),
            announcement_picker: None,
            channel_members_panel: None,
            task_title: TextEdit::default(),
            task_status_panel: None,
            task_comment_drafts,
            workspace_tasks: None,
            artifacts_page: None,
            show_task_board: false,
            drafts,
            composer_previews: Default::default(),
            pending_quotes: Default::default(),
            composer_link: None,
            pending_files,
            failed_draft_saves: Default::default(),
            task_composers: Default::default(),
            draft_list: None,
            saved_list: None,
            showing_inbox: false,
            inbox_view: InboxView::Unread,
            inbox_mentions: Vec::new(),
            mention_limit: 100,
            channel_name: TextEdit::default(),
            creating_channel: false,
            creating_private_channel: false,
            search: None,
            message_edit: None,
            reference_navigation: None,
            pending_delete: None,
            reaction_picker: None,
            forward: None,
            forward_selection: None,
            task_from_message: None,
            error: None,
        };
        state.draft_mut(None);
        state.reload_workspace_avatar();
        Ok(state)
    }

    fn init() -> Self {
        let path = workspace_path();
        let mut state = open_workspace(&path)
            .and_then(|db| Ok(Self::load(db)?))
            .unwrap_or_else(|error| {
                let message = format!("Could not open {}. {error}", path.display());
                eprintln!("{message}");
                #[cfg(all(target_os = "windows", not(debug_assertions), not(test)))]
                rfd::MessageDialog::new()
                    .set_level(rfd::MessageLevel::Error)
                    .set_title("Could not open Raft")
                    .set_description(message)
                    .show();
                std::process::exit(1);
            });
        state.local_workspaces = Some(raft_rune::local_workspaces());
        state
    }

    fn draft_mut(&mut self, parent: Option<i64>) -> &mut TextEdit {
        self.drafts.entry((self.active, parent)).or_default()
    }

    fn persist_draft(&mut self, channel: i64, parent: Option<i64>) {
        self.persist_workspace_draft(channel, DraftTarget::Conversation(parent));
    }

    fn write_workspace_draft(&self, channel: i64, target: DraftTarget) -> Result<(), String> {
        let draft = match target {
            DraftTarget::Conversation(parent) => self.drafts.get(&(channel, parent)),
            DraftTarget::Task(task) => self.task_comment_drafts.get(&task),
        };
        if let Some(draft) = draft {
            let body = rich_composer::markdown(draft).map_err(|error| error.to_string())?;
            self.db
                .save_draft_for(channel, target, &body)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    fn persist_workspace_draft(&mut self, channel: i64, target: DraftTarget) {
        match self.write_workspace_draft(channel, target) {
            Ok(()) => {
                self.failed_draft_saves.remove(&(channel, target));
            }
            Err(error) => {
                self.failed_draft_saves.insert((channel, target));
                self.error = Some(format!("Could not save the draft. {error}"));
            }
        }
    }

    fn composer_field_mut(&mut self, field: ComposerField) -> Option<&mut TextEdit> {
        match field {
            ComposerField::Draft(channel, parent) => self.drafts.get_mut(&(channel, parent)),
            ComposerField::Edit(id) => self
                .message_edit
                .as_mut()
                .filter(|edit| edit.id == id)
                .map(|edit| &mut edit.draft),
            ComposerField::TaskComment(_, task) => self.task_comment_drafts.get_mut(&task),
            ComposerField::TaskCommentEdit(id) => self
                .task_status_panel
                .as_mut()?
                .comment_change
                .as_mut()
                .filter(|change| change.id == id)?
                .draft
                .as_mut(),
            ComposerField::Forward(id, in_timeline) => self
                .forward
                .as_mut()
                .filter(|form| form.id == id && form.in_timeline == in_timeline)
                .map(|form| &mut form.note),
            ComposerField::ArtifactComment(id) => self.artifact_comment_body_mut(id),
            ComposerField::ArtifactReviewSummary(id, revision) => {
                self.artifact_review_summary_mut(id, revision)
            }
        }
    }

    fn toggle_composer_mode(&mut self, field: ComposerField) {
        let Some(edit) = self.composer_field_mut(field) else {
            return;
        };
        let result = if edit.is_rich() {
            rich_composer::markdown(edit)
                .map(|body| TextEdit::new(body.as_ref()))
                .map_err(|error| error.to_string())
        } else {
            rich_composer::from_markdown(&edit.text).map_err(str::to_owned)
        };
        match result {
            Ok(replacement) => {
                *edit = replacement;
                self.composer_link = None;
                self.reference_navigation = None;
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn apply_composer_format(
        &mut self,
        field: ComposerField,
        format: Format,
        input: &str,
        tx: &mut Tx,
    ) {
        let Some(edit) = self.composer_field_mut(field) else {
            return;
        };
        if edit.is_rich() && format == Format::Link {
            let mut range = edit.range();
            let url = edit.active_link().unwrap_or_default().to_owned();
            if range.0 == range.1
                && !url.is_empty()
                && let Some(link) = edit.marks().iter().find(|mark| {
                    mark.mark.link_url() == Some(url.as_str())
                        && mark.start <= range.0
                        && range.0 <= mark.end
                })
            {
                range = (link.start, link.end);
            }
            self.composer_link = Some(ComposerLink {
                field,
                input: input.to_owned(),
                range,
                source: edit.text.clone(),
                url: TextEdit::new(url),
                error: None,
            });
            tx.focus_when_shown("composer-link-url", true);
            return;
        }
        format.apply(edit);
        self.persist_composer_field(field);
        tx.focus_when_shown(input.to_owned(), false);
    }

    fn finish_composer_link(&mut self, remove: bool, tx: &mut Tx) {
        let Some(mut link) = self.composer_link.take() else {
            return;
        };
        let url = link.url.text.trim();
        if !remove && !rich_composer::valid_link(url) {
            link.error = Some("Enter an HTTP, HTTPS, or email link.".into());
            self.composer_link = Some(link);
            return;
        }
        let Some(edit) = self.composer_field_mut(link.field) else {
            return;
        };
        if edit.text != link.source {
            self.error = Some("Select the text again to edit its link.".into());
            return;
        }
        edit.undo_group(|edit| {
            let (start, end) = link.range;
            edit.set_selection(start, end);
            if !remove && start == end {
                edit.insert(url);
                edit.set_selection(start, start + url.len());
            }
            edit.set_link((!remove).then_some(url));
        });
        self.persist_composer_field(link.field);
        tx.focus_when_shown(link.input, false);
    }

    fn persist_composer_field(&mut self, field: ComposerField) {
        match field {
            ComposerField::Draft(channel, parent) => self.persist_draft(channel, parent),
            ComposerField::TaskComment(channel, task) => {
                self.persist_task_comment_draft(channel, task)
            }
            ComposerField::ArtifactReviewSummary(id, revision) => {
                self.persist_artifact_review_summary(id, revision)
            }
            ComposerField::Edit(_)
            | ComposerField::TaskCommentEdit(_)
            | ComposerField::Forward(..)
            | ComposerField::ArtifactComment(_) => (),
        }
    }

    fn persist_task_comment_draft(&mut self, channel: i64, task: i64) {
        self.persist_workspace_draft(channel, DraftTarget::Task(task));
    }

    fn reference_suggestions(
        &self,
        editor: ComposerField,
    ) -> Option<(ReferenceQuery, Vec<ReferenceSuggestion<'_>>, usize)> {
        let (channel, edit) = match editor {
            ComposerField::Draft(channel, parent) => {
                (channel, self.drafts.get(&(channel, parent))?)
            }
            ComposerField::Edit(id) => (
                self.active,
                &self
                    .message_edit
                    .as_ref()
                    .filter(|edit| edit.id == id)?
                    .draft,
            ),
            ComposerField::TaskComment(..)
            | ComposerField::TaskCommentEdit(_)
            | ComposerField::Forward(..)
            | ComposerField::ArtifactComment(_)
            | ComposerField::ArtifactReviewSummary(..) => return None,
        };
        if !edit.focused || edit.anchor != edit.focus {
            return None;
        }
        let query = query_at(&edit.text, edit.focus)?;
        let selected = match &self.reference_navigation {
            Some(nav) if nav.editor == editor && nav.query == query => nav.selected?,
            _ => 0,
        };
        let mut ranked = Vec::new();
        let rank = |code: &str, name: &str| {
            let code = code.to_lowercase();
            if code.starts_with(&query.prefix) {
                return Some(0);
            }
            let name = name.to_lowercase();
            if name
                .split_whitespace()
                .any(|word| word.starts_with(&query.prefix))
            {
                Some(1)
            } else if code.contains(&query.prefix) || name.contains(&query.prefix) {
                Some(2)
            } else {
                None
            }
        };
        match query.kind {
            QueryKind::Agent => {
                let peer = self
                    .channels
                    .iter()
                    .find(|place| place.id == channel)?
                    .direct_handle
                    .as_deref();
                ranked.extend(
                    self.agents
                        .iter()
                        .filter(|agent| peer.is_none_or(|peer| agent.handle == peer))
                        .filter_map(|agent| {
                            Some((
                                rank(&agent.handle, &agent.member.display_name)?,
                                ReferenceSuggestion::Agent(agent),
                            ))
                        }),
                );
            }
            QueryKind::Channel => ranked.extend(
                self.channels
                    .iter()
                    .filter(|place| place.direct_handle.is_none())
                    .filter_map(|place| {
                        Some((
                            rank(&place.name, &place.name)?,
                            ReferenceSuggestion::Channel(place),
                        ))
                    }),
            ),
            QueryKind::Task => ranked.extend(self.tasks.iter().filter_map(|task| {
                Some((
                    rank(&task.id.to_string(), &task.title)?,
                    ReferenceSuggestion::Task(task),
                ))
            })),
            QueryKind::Artifact => ranked.extend(
                self.db
                    .artifacts(self.local_member.id, Some(channel))
                    .ok()?
                    .into_iter()
                    .filter_map(|artifact| {
                        Some((
                            rank(&artifact.id.to_string(), &artifact.title)?,
                            ReferenceSuggestion::Artifact(artifact),
                        ))
                    }),
            ),
        }
        ranked.sort_by_key(|(rank, _)| *rank);
        let matches: Vec<_> = ranked.into_iter().take(4).map(|(_, agent)| agent).collect();
        let last = matches.len().checked_sub(1)?;
        Some((query, matches, selected.min(last)))
    }

    fn reference_key(&mut self, editor: ComposerField, event: &rune::KeyEvent) -> bool {
        use rune::Key;
        if event.mods.cmd
            || event.mods.ctrl
            || event.mods.alt
            || event.mods.shift
            || !matches!(
                event.key,
                Key::Down | Key::Up | Key::Escape | Key::Enter | Key::Tab
            )
        {
            return false;
        }
        let Some((query, suggestions, selected)) = self.reference_suggestions(editor) else {
            return false;
        };
        let selected = match event.key {
            Key::Escape => None,
            Key::Down => Some((selected + 1) % suggestions.len()),
            Key::Up => Some((selected + suggestions.len() - 1) % suggestions.len()),
            Key::Enter | Key::Tab => {
                let value = suggestions[selected].value();
                self.insert_reference(editor, query, &value);
                return true;
            }
            _ => unreachable!(),
        };
        self.reference_navigation = Some(ReferenceNavigation {
            editor,
            query,
            selected,
        });
        true
    }

    fn insert_reference(&mut self, editor: ComposerField, query: ReferenceQuery, value: &str) {
        let Some(edit) = self.composer_field_mut(editor) else {
            return;
        };
        if query_at(&edit.text, edit.focus).as_ref() != Some(&query) {
            return;
        }
        let suffix = edit.text[query.range.end..].chars().next();
        edit.undo_group(|edit| {
            edit.set_selection(query.range.start, query.range.end);
            if suffix.is_none() {
                edit.insert(&format!("{value} "));
            } else {
                edit.insert(value);
                if suffix == Some(' ') {
                    edit.set_caret(edit.focus + 1);
                }
            }
        });
        self.reference_navigation =
            query_at(&edit.text, edit.focus).map(|query| ReferenceNavigation {
                editor,
                query,
                selected: None,
            });
        if let ComposerField::Draft(channel, parent) = editor {
            self.persist_draft(channel, parent);
        }
    }

    fn select(&mut self, id: i64) {
        self.select_channel(id, true);
    }

    fn select_channel(&mut self, id: i64, mark_read: bool) {
        match self
            .db
            .history_page(id, None, HistorySlice::Latest, HISTORY_PAGE_SIZE)
            .and_then(|page| Ok((page, self.db.tasks(id)?)))
        {
            Ok((page, tasks)) => {
                if self.active != id {
                    self.showing_channel_details = false;
                    self.task_status_panel = None;
                    self.message_edit = None;
                    self.task_title.replace_text("");
                    self.thread = None;
                }
                self.active = id;
                self.profile_edit = None;
                self.members_page = None;
                self.computer_page = None;
                self.channel_action = None;
                if self.workspace_tasks.take().is_some() {
                    self.task_status_panel = None;
                }
                self.pending_delete = None;
                self.composer_link = None;
                self.reaction_picker = None;
                self.forward = None;
                self.forward_selection = None;
                self.task_from_message = None;
                self.draft_list = None;
                self.artifacts_page = None;
                self.saved_list = None;
                self.showing_inbox = false;
                self.search = None;
                self.set_history(None, HistorySlice::Latest, page);
                self.tasks = tasks;
                self.draft_mut(None);
                self.error = None;
                if mark_read {
                    self.mark_visible_read(None);
                }
                if self.channel_files.is_some() {
                    self.refresh_channel_files(true);
                }
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn open_thread(&mut self, id: i64) {
        match self.load_thread(id, HistorySlice::Latest) {
            Ok(()) => self.mark_visible_read(Some(id)),
            Err(error) => self.error = Some(format!("Could not open the thread. {error}")),
        }
    }

    fn load_thread(&mut self, id: i64, slice: HistorySlice) -> rusqlite::Result<()> {
        let root = self
            .db
            .message_at(self.active, None, id)?
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let page = self
            .db
            .history_page(self.active, Some(id), slice, HISTORY_PAGE_SIZE)?;
        if self.thread != Some(id) {
            self.thread_outline = None;
        }
        self.thread = Some(id);
        self.thread_root = Some(root);
        self.pending_delete = None;
        self.set_history(Some(id), slice, page);
        self.showing_tasks = false;
        self.showing_channel_details = false;
        self.channel_files = None;
        self.draft_mut(Some(id));
        self.refresh_thread_outline()?;
        self.error = None;
        Ok(())
    }

    fn set_history(&mut self, parent: Option<i64>, slice: HistorySlice, page: MessagePage) {
        let position = HistoryPosition {
            slice,
            has_older: page.has_older,
            has_newer: page.has_newer,
        };
        if parent.is_some() {
            self.replies = page.messages;
            self.thread_history = position;
        } else {
            self.messages = page.messages;
            self.channel_history = position;
        }
    }

    fn page_history(&mut self, parent: Option<i64>, direction: HistoryDirection, tx: &mut Tx) {
        let messages = if parent.is_some() {
            &self.replies
        } else {
            &self.messages
        };
        let slice = match direction {
            HistoryDirection::Older => messages
                .first()
                .map(|message| HistorySlice::Before(message.id)),
            HistoryDirection::Newer => messages
                .last()
                .map(|message| HistorySlice::After(message.id)),
            HistoryDirection::Latest => Some(HistorySlice::Latest),
        };
        let Some(slice) = slice else { return };
        match self
            .db
            .history_page(self.active, parent, slice, HISTORY_PAGE_SIZE)
        {
            Ok(page) if !page.messages.is_empty() => {
                let edge = match direction {
                    HistoryDirection::Newer => page.messages.first(),
                    HistoryDirection::Older | HistoryDirection::Latest => page.messages.last(),
                }
                .unwrap()
                .id;
                self.set_history(parent, slice, page);
                self.error = None;
                self.mark_visible_read(parent);
                self.scroll_history_to(parent, edge, tx);
            }
            Ok(_) => self.refresh_messages(),
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn scroll_history_to(&self, parent: Option<i64>, id: i64, tx: &mut Tx) {
        let list = parent.map_or_else(
            || format!("timeline-{}", self.active),
            |root| format!("replies-{root}"),
        );
        tx.scroll_into_view_in(list, format!("post-{}-{id}", parent.is_none()));
    }
    fn mark_visible_read(&mut self, parent: Option<i64>) {
        let messages = if parent.is_some() {
            &self.replies
        } else {
            &self.messages
        };
        let marker = self.unread.iter().any(|entry| {
            entry.channel_id == self.active && entry.parent_id == parent && entry.manually_unread
        });
        if !messages.is_empty() || marker {
            let member = self.local_member.id;
            match self
                .db
                .mark_read(
                    member,
                    self.active,
                    parent,
                    messages.last().map_or(0, |message| message.id),
                )
                .and_then(|()| self.db.unread_conversations(member))
            {
                Ok(unread) => self.unread = unread,
                Err(error) => self.error = Some(format!("Could not update read progress. {error}")),
            }
        }
    }

    fn mark_channel_read(&mut self, channel: i64) {
        let result = self
            .db
            .history_page(channel, None, HistorySlice::Latest, 1)
            .and_then(|page| {
                self.db.mark_read(
                    self.local_member.id,
                    channel,
                    None,
                    page.messages.last().map_or(0, |message| message.id),
                )
            })
            .and_then(|()| self.refresh_thread_activity());
        self.error = result
            .err()
            .map(|error| format!("Could not mark the channel read. {error}"));
    }

    fn show_drafts(&mut self) {
        match self.db.drafts() {
            Ok(mut drafts) => {
                self.profile_edit = None;
                self.members_page = None;
                self.computer_page = None;
                drafts.retain(|draft| !draft.body.trim().is_empty() || !draft.files.is_empty());
                self.draft_list = Some(drafts);
                self.artifacts_page = None;
                self.saved_list = None;
                self.showing_inbox = false;
                self.workspace_tasks = None;
                self.search = None;
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn show_saved(&mut self) {
        match self.db.saved_messages() {
            Ok(saved) => {
                self.profile_edit = None;
                self.members_page = None;
                self.computer_page = None;
                self.artifacts_page = None;
                self.saved_list = Some(saved);
                self.draft_list = None;
                self.showing_inbox = false;
                self.workspace_tasks = None;
                self.search = None;
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn show_inbox(&mut self) {
        self.showing_inbox = true;
        self.profile_edit = None;
        self.members_page = None;
        self.computer_page = None;
        self.draft_list = None;
        self.artifacts_page = None;
        self.saved_list = None;
        self.workspace_tasks = None;
        self.search = None;
        self.error = None;
        if self.inbox_view == InboxView::Mentions {
            self.select_inbox_view(InboxView::Mentions);
        }
    }

    fn select_inbox_view(&mut self, view: InboxView) {
        self.inbox_view = view;
        self.error = if view == InboxView::Mentions {
            self.refresh_inbox_mentions()
                .err()
                .map(|error| error.to_string())
        } else {
            None
        };
    }

    fn refresh_inbox_mentions(&mut self) -> rusqlite::Result<()> {
        self.inbox_mentions = self.db.inbox_mentions(
            self.local_member.id,
            Some(self.mention_limit.saturating_add(1)),
        )?;
        Ok(())
    }

    fn show_more_inbox_mentions(&mut self) {
        self.mention_limit = self.mention_limit.saturating_add(100);
        self.select_inbox_view(InboxView::Mentions);
    }

    fn open_conversation_source(&mut self, channel: i64, target: MentionTarget, tx: &mut Tx) {
        match target {
            MentionTarget::Message { id, parent } => self.reveal_message(channel, id, parent, tx),
            MentionTarget::TaskComment { id, task } => {
                self.open_task_in_channel(channel, task, tx);
                if self.error.is_none() {
                    tx.scroll_into_view(format!("task-comment-{id}"));
                }
            }
        }
    }

    fn finish_inbox_conversation(&mut self, channel: i64, parent: Option<i64>, through: i64) {
        let member = self.local_member.id;
        self.error = self
            .db
            .mark_read(member, channel, parent, through)
            .and_then(|()| self.refresh_thread_activity())
            .err()
            .map(|error| format!("Could not mark the conversation done. {error}"));
    }

    fn finish_inbox_task(&mut self, task: i64, through: i64) {
        let member = self.local_member.id;
        self.error = self
            .db
            .mark_task_comments_read(member, task, through)
            .and_then(|()| self.refresh_task_follows())
            .err()
            .map(|error| format!("Could not mark the task discussion done. {error}"));
    }

    fn open_reminder_form(&mut self, anchor: Option<ReminderAnchor>, title: String, tx: &mut Tx) {
        self.show_inbox();
        self.inbox_view = InboxView::Reminders;
        self.reminder_draft = Some(ReminderDraft {
            title: TextEdit::new(title),
            minutes: TextEdit::new("15"),
            repeat_minutes: TextEdit::default(),
            calendar: false,
            calendar_rule: TextEdit::default(),
            calendar_zone: TextEdit::new(reminders::system_zone()),
            anchor,
            original: None,
        });
        tx.focus_when_shown("reminder-title", true);
    }

    fn edit_reminder(&mut self, id: i64, tx: &mut Tx) {
        let reminder = match self.db.reminder(self.local_member.id, id) {
            Ok(reminder) if reminder.status == "scheduled" => reminder,
            Ok(_) | Err(rusqlite::Error::QueryReturnedNoRows) => {
                self.error = Some("The reminder is no longer scheduled.".into());
                return;
            }
            Err(error) => {
                self.error = Some(error.to_string());
                return;
            }
        };
        let zone = reminders::system_zone();
        let (repeat_minutes, calendar_rule, calendar_zone) = match &reminder.repeat {
            Some(Repeat::Interval(seconds)) => (
                if seconds % 60 == 0 {
                    (seconds / 60).to_string()
                } else {
                    format!("{seconds}s")
                },
                String::new(),
                zone,
            ),
            Some(Repeat::Calendar(rule)) => (String::new(), rule.request(), rule.zone()),
            None => (String::new(), String::new(), zone),
        };
        self.show_inbox();
        self.inbox_view = InboxView::Reminders;
        self.reminder_draft = Some(ReminderDraft {
            title: TextEdit::new(reminder.title.clone()),
            minutes: TextEdit::default(),
            repeat_minutes: TextEdit::new(repeat_minutes),
            calendar: matches!(reminder.repeat, Some(Repeat::Calendar(_))),
            calendar_rule: TextEdit::new(calendar_rule),
            calendar_zone: TextEdit::new(calendar_zone),
            anchor: reminder.anchor,
            original: Some(reminder),
        });
        self.error = None;
        tx.focus_when_shown("reminder-title", true);
    }

    fn save_reminder(&mut self) {
        let Some(draft) = &self.reminder_draft else {
            return;
        };
        let title = draft.title.text.trim();
        if title.is_empty() || title.chars().count() > 120 || title.contains(char::is_control) {
            self.error = Some("Enter a reminder title between 1 and 120 characters.".into());
            return;
        }
        let (due, repeat) = match draft.timing(reminders::now()) {
            Ok(timing) => timing,
            Err(error) => {
                self.error = Some(error.into());
                return;
            }
        };
        let saved = if let Some(original) = &draft.original {
            self.db.update_reminder(
                self.local_member.id,
                original.id,
                original.revision,
                title,
                due,
                repeat,
            )
        } else {
            self.db
                .schedule_reminder(self.local_member.id, title, due, repeat, draft.anchor)
                .map(|_| true)
        };
        match saved {
            Ok(true) => {
                self.reminder_draft = None;
                self.error = self
                    .refresh_reminders()
                    .err()
                    .map(|error| error.to_string());
            }
            Ok(false) => {
                self.error = Some(
                    "The reminder changed. Close this form and reopen it to try again.".into(),
                );
            }
            Err(error) => self.error = Some(format!("Could not save the reminder. {error}")),
        }
    }

    fn refresh_reminders(&mut self) -> rusqlite::Result<()> {
        self.reminders = self
            .db
            .reminders(self.local_member.id, self.show_finished_reminders)?;
        self.refresh_reminder_history()
    }

    fn refresh_reminder_history(&mut self) -> rusqlite::Result<()> {
        if let Some((id, events)) = &mut self.reminder_history {
            if self.reminders.iter().any(|reminder| reminder.id == *id) {
                *events = self.db.reminder_history(self.local_member.id, *id)?;
            } else {
                self.reminder_history = None;
            }
        }
        Ok(())
    }

    fn toggle_finished_reminders(&mut self) {
        self.show_finished_reminders = !self.show_finished_reminders;
        self.error = self
            .refresh_reminders()
            .err()
            .map(|error| error.to_string());
    }

    fn toggle_reminder_history(&mut self, id: i64) {
        if self
            .reminder_history
            .as_ref()
            .is_some_and(|(old, _)| *old == id)
        {
            self.reminder_history = None;
            return;
        }
        match self.db.reminder_history(self.local_member.id, id) {
            Ok(events) => {
                self.reminder_history = Some((id, events));
                self.error = None;
            }
            Err(error) => self.error = Some(format!("Could not open reminder history. {error}")),
        }
    }

    fn poll_reminders(&mut self) -> rusqlite::Result<bool> {
        let fired = self.db.fire_due_workspace_reminders(reminders::now())?;
        if fired {
            self.refresh_reminders()?;
        }
        Ok(fired)
    }

    fn change_reminder(&mut self, id: i64, revision: i64, change: ReminderChange) {
        let changed = self
            .db
            .change_reminder(self.local_member.id, id, revision, change);
        self.error = match changed.and_then(|changed| self.refresh_reminders().map(|()| changed)) {
            Ok(true) => None,
            Ok(false) => Some("That reminder changed. Review its current status.".into()),
            Err(error) => Some(format!("Could not update the reminder. {error}")),
        };
    }

    fn reveal_reminder_source(&mut self, anchor: ReminderAnchor, tx: &mut Tx) {
        match self.db.message_parent(anchor.channel, anchor.message) {
            Ok(parent) => self.reveal_message(anchor.channel, anchor.message, parent, tx),
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                self.error = Some("The reminder's source message is no longer available.".into())
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn open_conversation(&mut self, channel: i64, root: Option<i64>) {
        self.channel_files = None;
        self.select_channel(channel, root.is_none());
        if self.error.is_some() {
            return;
        }
        self.showing_tasks = false;
        self.showing_channel_details = false;
        self.thread = None;
        if let Some(root) = root {
            self.open_thread(root);
        }
    }

    fn open_message_link(&mut self, url: &str, tx: &mut Tx) {
        let reference = if url.starts_with(references::PREFIX) || url.starts_with("artifact:") {
            match self.db.resolve_pasted_reference(self.local_member.id, url) {
                Ok(reference) => reference,
                Err(error) => {
                    self.error = Some(error.to_string());
                    return;
                }
            }
        } else {
            match self.db.resolve_hosted_link(self.local_member.id, url) {
                Ok(None) => {
                    self.error = tx.open_url(url).err().map(|error| error.to_string());
                    return;
                }
                Ok(reference) => reference,
                Err(error) => {
                    self.error = Some(error.to_string());
                    return;
                }
            }
        };
        match reference {
            Some(reference) => self.open_workspace_reference(reference, tx),
            None if self.offer_workspace_for_link(url) => (),
            None => self.error = Some("That workspace link is no longer available.".into()),
        }
    }

    fn open_copied_link(&mut self, tx: &mut Tx) {
        let Some(search) = &self.search else { return };
        let input = search.query.text.clone();
        match self
            .db
            .resolve_pasted_reference(self.local_member.id, &input)
        {
            Ok(Some(reference)) => self.open_workspace_reference(reference, tx),
            Ok(None) if self.offer_workspace_for_link(&input) => (),
            Ok(None) => {
                self.error =
                    Some("This link does not point to an available item in this workspace.".into())
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn open_workspace_reference(&mut self, reference: Reference, tx: &mut Tx) {
        match reference {
            Reference::Agent(member)
                if self.agents.iter().any(|agent| agent.member.id == member) =>
            {
                self.open_agent_conversation(member);
            }
            Reference::Channel(channel, root)
                if self.channels.iter().any(|place| place.id == channel) =>
            {
                self.open_conversation(channel, root);
            }
            Reference::Task(channel, task)
                if self.channels.iter().any(|place| place.id == channel) =>
            {
                self.open_task_in_channel(channel, task, tx);
            }
            Reference::Message(channel, message)
                if self.channels.iter().any(|place| place.id == channel) =>
            {
                match self.db.message_parent(channel, message) {
                    Ok(parent) => self.reveal_message(channel, message, parent, tx),
                    Err(rusqlite::Error::QueryReturnedNoRows) => {
                        self.error =
                            Some("That message is no longer available in this channel.".into())
                    }
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
            Reference::Artifact(reference) => self.open_artifact_reference(reference),
            _ => self.error = Some("That workspace link is no longer available.".into()),
        }
    }

    fn set_message_saved(&mut self, id: i64, saved: bool) {
        match self
            .db
            .set_message_saved(id, saved)
            .and_then(|()| self.refresh_thread_activity())
        {
            Ok(()) if self.saved_list.is_some() => self.show_saved(),
            Ok(()) => self.refresh_messages(),
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn refresh_thread_activity(&mut self) -> rusqlite::Result<()> {
        let member = self.local_member.id;
        let followed_threads = self.db.followed_threads(member)?;
        let unread = self.db.unread_conversations(member)?;
        self.followed_threads = followed_threads;
        self.unread = unread;
        Ok(())
    }

    fn set_thread_followed(&mut self, root: i64, followed: bool) {
        self.error = self
            .db
            .set_thread_followed(self.local_member.id, self.active, root, followed)
            .and_then(|()| self.refresh_thread_activity())
            .err()
            .map(|error| format!("Could not update the thread. {error}"));
    }

    fn mark_thread_unread(&mut self, root: i64) {
        self.error = self
            .db
            .mark_thread_unread(self.local_member.id, self.active, root)
            .and_then(|()| self.refresh_thread_activity())
            .err()
            .map(|error| format!("Could not mark the thread unread. {error}"));
    }

    fn mark_unread_from(&mut self, channel: i64, parent: Option<i64>, message: Option<i64>) {
        self.error = self
            .db
            .mark_unread_from(self.local_member.id, channel, parent, message)
            .and_then(|()| self.refresh_thread_activity())
            .err()
            .map(|error| format!("Could not mark unread. {error}"));
    }

    fn set_reaction(&mut self, id: i64, reaction: &str, selected: bool) {
        match self.db.set_reaction(self.active, id, reaction, selected) {
            Ok(()) => {
                self.reaction_picker = None;
                self.refresh_messages();
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn send_forward(&mut self, tx: &mut Tx) {
        let Some(form) = &self.forward else { return };
        let Some(&target) = form.targets.first() else {
            self.error = Some("Choose at least one destination.".into());
            return;
        };
        let note = match rich_composer::markdown(&form.note) {
            Ok(note) => note,
            Err(error) => {
                self.error = Some(error.to_string());
                return;
            }
        };
        let (channel, parent, ids) = match &form.bundle {
            Some(source) => (
                source.channel,
                source.parent,
                source.ids.iter().copied().collect::<Vec<_>>(),
            ),
            None => (self.active, None, vec![form.id]),
        };
        let forwarded = self
            .db
            .forward_to_many(channel, parent, &ids, &form.targets, &note);
        match forwarded {
            Ok(ids) => self.reveal_message(target.channel, ids[0], target.parent, tx),
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                self.error =
                    Some("A source message or the destination is no longer available.".into());
            }
            Err(error) => self.error = Some(format!("Could not forward the message. {error}")),
        }
    }

    fn resume_draft(&mut self, channel: i64, parent: Option<i64>, tx: &mut Tx) {
        self.channel_files = None;
        self.select(channel);
        if self.error.is_some() {
            return;
        }
        self.showing_tasks = false;
        self.showing_channel_details = false;
        if let Some(root) = parent {
            self.open_thread(root);
            if self.error.is_none() {
                tx.focus_when_shown(format!("reply-{root}"), true);
            }
        } else {
            self.thread = None;
            tx.focus_when_shown(format!("message-{channel}"), true);
        }
    }

    fn resume_task_comment_draft(&mut self, channel: i64, task: i64, body: &str, tx: &mut Tx) {
        self.task_comment_drafts
            .entry(task)
            .or_insert_with(|| TextEdit::new(body));
        self.open_task_in_channel(channel, task, tx);
        if self.error.is_none() && !self.channel_archived(channel) {
            tx.scroll_into_view("task-comment-draft");
            tx.focus_when_shown("task-comment-draft", true);
        }
    }

    fn send(&mut self, parent: Option<i64>, force_task: bool) {
        let key = (self.active, parent);
        let as_task =
            parent.is_none() && (force_task || self.task_composers.contains(&self.active));
        let body = match rich_composer::markdown(&self.drafts[&key]) {
            Ok(body) => body,
            Err(error) => {
                self.error = Some(error.to_string());
                return;
            }
        };
        let file_key = (self.active, DraftTarget::Conversation(parent));
        let file_ids: Vec<_> = self
            .pending_files
            .get(&file_key)
            .into_iter()
            .flatten()
            .map(|file| file.id)
            .collect();
        let quote = self
            .pending_quotes
            .get(&key)
            .map(|quote| (quote.id, quote.excerpt.as_str()));
        if body.trim().is_empty() && file_ids.is_empty() && quote.is_none() {
            return;
        }
        if as_task && body.trim().is_empty() {
            self.error = Some("Write a message to create a task.".into());
            return;
        }
        let sent = match quote {
            Some(quote) => self.db.send_quoted_draft_as(
                self.local_member.id,
                self.active,
                parent,
                &body,
                &file_ids,
                as_task,
                quote,
            ),
            None => self.db.send_draft_as(
                self.local_member.id,
                self.active,
                parent,
                &body,
                &file_ids,
                as_task,
            ),
        };
        if let Err(error) = sent {
            self.error = Some(error.to_string());
            return;
        }
        self.draft_mut(parent).replace_text("");
        self.composer_link = None;
        self.composer_previews.remove(&key);
        self.pending_quotes.remove(&key);
        self.pending_files.remove(&file_key);
        if parent.is_some() {
            self.thread_history.slice = HistorySlice::Latest;
        } else {
            self.channel_history.slice = HistorySlice::Latest;
        }
        self.refresh_messages();
        if parent.is_some()
            && self.error.is_none()
            && let Err(error) = self.refresh_thread_activity()
        {
            self.error = Some(error.to_string());
        }
        if as_task {
            self.task_composers.remove(&key.0);
            if self.error.is_none() {
                self.refresh_tasks();
            }
        }
    }

    fn attach_files(&mut self, channel: i64, target: DraftTarget, paths: &[PathBuf]) {
        if paths.is_empty() || self.channel_archived(channel) {
            return;
        }
        let files = self
            .pending_files
            .get(&(channel, target))
            .map_or(&[][..], Vec::as_slice);
        let total = files.iter().map(|file| file.byte_count).sum();
        match load_attachment_files(paths, files.len(), total) {
            Ok(staged) => match self.db.add_draft_attachments_for(channel, target, &staged) {
                Ok(files) => {
                    self.pending_files.insert((channel, target), files);
                    self.error = None;
                }
                Err(error) => self.error = Some(format!("Could not attach files. {error}")),
            },
            Err(error) => self.error = Some(format!("Could not attach files. {error}")),
        }
    }

    fn remove_draft_attachment(&mut self, channel: i64, target: DraftTarget, id: i64) {
        match self.db.remove_draft_attachment_for(channel, target, id) {
            Ok(files) => {
                if files.is_empty() {
                    self.pending_files.remove(&(channel, target));
                } else {
                    self.pending_files.insert((channel, target), files);
                }
                self.error = None;
            }
            Err(error) => self.error = Some(format!("Could not remove the attachment. {error}")),
        }
    }

    fn export_attachment(&mut self, id: i64, name: &str) {
        let Some(path) = rfd::FileDialog::new()
            .set_title("Save attachment")
            .set_file_name(name)
            .save_file()
        else {
            return;
        };
        self.error = self
            .export_attachment_to(id, &path)
            .err()
            .map(|error| format!("Could not save attachment. {error}"));
    }

    fn export_attachment_to(
        &self,
        id: i64,
        path: &std::path::Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let bytes = self.db.attachment_bytes(id)?;
        save_attachment_to(path, &bytes)?;
        Ok(())
    }

    fn refresh_messages(&mut self) {
        match self.read_visible_messages() {
            Ok(history) => {
                self.replace_visible_messages(history);
                self.error = self
                    .refresh_thread_outline()
                    .err()
                    .map(|error| error.to_string());
                if self.channel_files.is_some() {
                    self.refresh_channel_files(false);
                }
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn refresh_history_page(
        &self,
        parent: Option<i64>,
        slice: HistorySlice,
    ) -> rusqlite::Result<(HistorySlice, MessagePage)> {
        let page = self
            .db
            .history_page(self.active, parent, slice, HISTORY_PAGE_SIZE)?;
        if page.messages.is_empty() && !matches!(slice, HistorySlice::Latest) {
            let latest = HistorySlice::Latest;
            Ok((
                latest,
                self.db
                    .history_page(self.active, parent, latest, HISTORY_PAGE_SIZE)?,
            ))
        } else {
            Ok((slice, page))
        }
    }

    fn read_visible_messages(&self) -> rusqlite::Result<LoadedHistory> {
        let channel = self.refresh_history_page(None, self.channel_history.slice)?;
        let thread = match self.thread {
            Some(id) => match self.db.message_at(self.active, None, id)? {
                Some(root) => {
                    let (slice, page) =
                        self.refresh_history_page(Some(id), self.thread_history.slice)?;
                    Some((root, slice, page))
                }
                None => None,
            },
            None => None,
        };
        Ok(LoadedHistory { channel, thread })
    }

    fn replace_visible_messages(&mut self, history: LoadedHistory) {
        self.set_history(None, history.channel.0, history.channel.1);
        match history.thread {
            Some((root, slice, page)) => {
                self.set_history(Some(root.id), slice, page);
                self.thread_root = Some(root);
            }
            None => {
                self.thread = None;
                self.thread_root = None;
                self.replies.clear();
            }
        }
    }

    fn poll_workspace(&mut self, now: f64, tx: &mut Tx) -> bool {
        const INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
        self.observe_navigation();
        let preview_changed = self.poll_artifact_pdf_page() | self.poll_attachment_previews();
        let transfer_changed = self.poll_workspace_transfer();
        if now < self.next_workspace_poll {
            return preview_changed || transfer_changed;
        }
        self.next_workspace_poll = now + INTERVAL.as_secs_f64();
        tx.wake_after(INTERVAL);
        let workers_changed = self.poll_workers();
        let workspace_changed = self.refresh_from_external_commit().unwrap_or(false);
        self.sync_window_appearance(tx);
        let reminders_changed = self.poll_reminders().unwrap_or(false);
        let attention_changed = self.update_desktop_attention(tx);
        let workers_started = self.poll_agent_wakes();
        if workspace_changed || workers_changed || workers_started {
            self.refresh_computer_runtimes();
        }
        workspace_changed
            || workers_changed
            || workers_started
            || reminders_changed
            || preview_changed
            || transfer_changed
            || attention_changed
    }

    fn refresh_from_external_commit(&mut self) -> rusqlite::Result<bool> {
        let version = self.db.data_version()?;
        if version == self.data_version {
            return Ok(false);
        }
        self.refresh_workspace_views()?;
        self.data_version = version;
        Ok(true)
    }

    fn refresh_workspace_views(&mut self) -> rusqlite::Result<()> {
        if self
            .attachment_preview
            .as_ref()
            .is_some_and(|preview| self.db.attachment_prefix(preview.id, 0).is_err())
        {
            self.attachment_preview = None;
        }
        let active_member = self.db.active_human_id()?;
        let local_member = self.db.member_by_id(active_member)?;
        let channels = self.db.channels_as(local_member.id)?;
        if !channels.iter().any(|channel| channel.id == self.active) {
            let removed = self.active;
            self.drafts.retain(|(channel, _), _| *channel != removed);
            self.composer_previews
                .retain(|(channel, _)| *channel != removed);
            self.channel_edits.remove(&removed);
            self.channel_files = None;
            self.announcement_picker = None;
            self.channel_members_panel = None;
            for task in &self.tasks {
                self.task_comment_drafts.remove(&task.id);
                self.task_composers.remove(&task.id);
            }
            let default = channels
                .iter()
                .map(|channel| channel.id)
                .min()
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            self.select(default);
        }
        let history = self.read_visible_messages()?;
        let humans = self.db.human_accounts()?;
        let agents = self.db.agent_identities()?;
        if let Some((channel, members)) = &mut self.channel_members_panel {
            *members = self.db.channel_members(local_member.id, *channel)?;
        }
        let send_with_modifier = self.db.send_with_modifier()?;
        let appearance_mode = self.db.appearance_mode()?;
        let workspace_theme = self.db.workspace_theme()?;
        let message_text_size = self.db.message_text_size()?;
        let notification_level = self.db.notification_level()?;
        let notification_pause_until = self.db.notification_pause_until()?;
        let channel_notification_levels = self.db.channel_notification_levels()?;
        let unread_mentions = self.db.unread_mention_watermarks(local_member.id)?;
        let unread = self.db.unread_conversations(self.local_member.id)?;
        let muted_channels = self.db.muted_channels(self.local_member.id)?;
        let followed_threads = self.db.followed_threads(self.local_member.id)?;
        let followed_tasks = self.db.followed_tasks(self.local_member.id)?;
        let reminders = self
            .db
            .reminders(self.local_member.id, self.show_finished_reminders)?;
        let tasks = self.db.tasks(self.active)?;
        let workspace_tasks = self
            .workspace_tasks
            .as_ref()
            .map(|_| self.db.workspace_tasks())
            .transpose()?;
        let task_available = self
            .task_status_panel
            .as_ref()
            .map(|panel| self.db.task_exists(panel.channel, panel.id))
            .transpose()?
            .unwrap_or(true);
        let task_details = self
            .task_status_panel
            .as_ref()
            .filter(|_| task_available)
            .map(|panel| {
                Ok::<_, rusqlite::Error>((
                    self.db.task_status_history(panel.channel, panel.id)?,
                    self.db.task_comments(panel.channel, panel.id)?,
                    load_task_search_hits(&self.db, panel)?,
                    panel
                        .revisions
                        .as_ref()
                        .map(|_| self.db.task_revision_history(panel.channel, panel.id))
                        .transpose()?,
                ))
            })
            .transpose()?;
        let files = self
            .channel_files
            .as_ref()
            .map(|panel| {
                self.read_channel_files(
                    &panel.query.text,
                    panel.files.len().max(CHANNEL_FILES_PAGE_SIZE),
                )
            })
            .transpose()?;
        let hits = self
            .search
            .as_ref()
            .and_then(|search| {
                let query = search.submitted.as_deref()?;
                Some(search.results(&self.db, self.local_member.id, query, search.result_limit))
            })
            .transpose()?;
        let mut drafts = self.db.drafts()?;
        self.pending_files = draft_attachment_map(&drafts);
        if self.draft_list.is_some() {
            drafts.retain(|draft| !draft.body.trim().is_empty() || !draft.files.is_empty());
            self.draft_list = Some(drafts);
        }
        self.replace_visible_messages(history);
        self.channels = channels;
        self.humans = humans;
        self.agents = agents;
        self.refresh_archived_agents()?;
        self.local_member = local_member;
        self.refresh_thread_outline()?;
        self.refresh_workspace_profile()?;
        self.send_with_modifier = send_with_modifier;
        self.appearance_mode = appearance_mode;
        self.workspace_theme = workspace_theme;
        self.message_text_size = message_text_size;
        self.apply_notification_levels(
            notification_level,
            channel_notification_levels,
            unread_mentions,
        );
        self.notification_pause_until = notification_pause_until;
        self.unread = unread;
        self.apply_notification_mutes(muted_channels);
        self.followed_threads = followed_threads;
        self.followed_tasks = followed_tasks;
        self.reminders = reminders;
        self.artifact_notices = self.db.unread_artifact_notices(self.local_member.id)?;
        self.refresh_reminder_history()?;
        self.tasks = tasks;
        if let (Some(workspace), Some(tasks)) = (&mut self.workspace_tasks, workspace_tasks) {
            workspace.tasks = tasks;
        }
        if !task_available {
            self.clear_deleted_task_panel();
        }
        if let (Some(panel), Some((history, comments, hits, revisions))) =
            (&mut self.task_status_panel, task_details)
        {
            panel.history = history;
            panel.comments = comments;
            panel.revisions = revisions;
            if let (Some(search), Some(hits)) = (&mut panel.comment_search, hits) {
                search.hits = hits;
            }
        }
        if let (Some(panel), Some((page, artifacts))) = (&mut self.channel_files, files) {
            panel.replace_files(page, artifacts);
        }
        if let (Some(search), Some(hits)) = (&mut self.search, hits) {
            search.set_results(hits);
        }
        self.attachment_artifacts = self.db.attachment_artifacts(self.local_member.id)?;
        self.refresh_artifacts()?;
        if self.showing_inbox && self.inbox_view == InboxView::Mentions {
            self.refresh_inbox_mentions()?;
        }
        Ok(())
    }

    fn confirm_message_delete(&mut self) {
        let Some((id, _)) = self.pending_delete else {
            return;
        };
        match self.db.delete_message(self.active, id) {
            Ok(()) => {
                self.pending_delete = None;
                if self.message_edit.as_ref().is_some_and(|edit| edit.id == id) {
                    self.message_edit = None;
                }
                self.refresh_messages();
                if self.error.is_none() {
                    self.refresh_tasks();
                }
                if self.error.is_none()
                    && let Err(error) = self.refresh_thread_activity()
                {
                    self.error = Some(error.to_string());
                }
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn save_message_edit(&mut self) {
        let Some(edit) = &mut self.message_edit else {
            return;
        };
        if edit.conflict.is_some() {
            return;
        }
        let markdown = match rich_composer::markdown(&edit.draft) {
            Ok(body) => body,
            Err(error) => {
                edit.error = Some(error.to_string());
                return;
            }
        };
        let body = markdown.trim();
        if body.is_empty() {
            edit.error = Some("Enter a message before saving.".into());
            return;
        }
        if body == edit.original {
            self.message_edit = None;
            return;
        }
        match self
            .db
            .edit_message(self.active, edit.id, &edit.original, body)
        {
            Ok(true) => {
                self.message_edit = None;
                self.refresh_messages();
                if self.error.is_none()
                    && let Err(error) = self.refresh_thread_activity()
                {
                    self.error = Some(error.to_string());
                }
            }
            Ok(false) => {
                let unavailable = match self.db.resolve_message(self.local_member.id, edit.id) {
                    Ok(Some((channel, _, current)))
                        if channel == self.active && current.body != edit.original =>
                    {
                        edit.conflict = Some(current.body);
                        None
                    }
                    Ok(Some((channel, _, _))) if channel == self.active => {
                        Some("This message can no longer be edited.".into())
                    }
                    Ok(_) => Some("This message is no longer available.".into()),
                    Err(error) => Some(error.to_string()),
                };
                edit.error = None;
                self.refresh_messages();
                if unavailable.is_some() {
                    self.error = unavailable;
                }
            }
            Err(error) => edit.error = Some(error.to_string()),
        }
    }

    fn create_channel(&mut self) {
        let name = self.channel_name.text.trim();
        if !valid_channel_name(name) {
            self.error = Some("Enter a channel name between 1 and 64 characters.".into());
            return;
        }
        match self
            .db
            .create_channel_with_visibility(
                self.local_member.id,
                name,
                "",
                self.creating_private_channel,
            )
            .and_then(|id| Ok((id, self.db.channels_as(self.local_member.id)?)))
        {
            Ok((id, channels)) => {
                self.channels = channels;
                self.channel_name.replace_text("");
                self.creating_channel = false;
                self.creating_private_channel = false;
                self.select(id);
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn toggle_channel_members_panel(&mut self, channel: i64) {
        if self
            .channel_members_panel
            .as_ref()
            .is_some_and(|(shown, _)| *shown == channel)
        {
            self.channel_members_panel = None;
            return;
        }
        match self.db.channel_members(self.local_member.id, channel) {
            Ok(members) => self.channel_members_panel = Some((channel, members)),
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn change_channel_member(&mut self, channel: i64, member: i64, joined: bool) {
        match self
            .db
            .set_channel_member(self.local_member.id, channel, member, joined)
            .and_then(|()| self.refresh_workspace_views())
        {
            Ok(()) => self.error = None,
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn change_channel_role(&mut self, channel: i64, member: i64, admin: bool) {
        match self
            .db
            .set_channel_role(self.local_member.id, channel, member, admin)
            .and_then(|()| self.refresh_workspace_views())
        {
            Ok(()) => self.error = None,
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn change_channel_visibility(&mut self, channel: i64, private: bool) {
        match self
            .db
            .set_channel_visibility(self.local_member.id, channel, private)
            .and_then(|()| self.refresh_workspace_views())
        {
            Ok(()) => self.error = None,
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn choose_channel_announcement(&mut self, channel: i64) {
        match self.db.artifacts(self.local_member.id, Some(channel)) {
            Ok(artifacts) => {
                self.announcement_picker = Some((channel, artifacts));
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn set_channel_announcement(&mut self, channel: i64, artifact: Option<i64>) {
        match self
            .db
            .set_channel_announcement(self.local_member.id, channel, artifact)
            .and_then(|()| self.db.channels_as(self.local_member.id))
        {
            Ok(channels) => {
                self.channels = channels;
                self.announcement_picker = None;
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn toggle_channel_details(&mut self) {
        self.showing_channel_details = !self.showing_channel_details;
        self.channel_action = None;
        self.showing_tasks = false;
        self.channel_files = None;
        self.thread = None;
        self.error = None;
        self.announcement_picker = None;
        self.channel_members_panel = None;
    }

    fn toggle_channel_files(&mut self) {
        if self.channel_files.take().is_none() {
            self.showing_channel_details = false;
            self.showing_tasks = false;
            self.thread = None;
            self.refresh_channel_files(true);
        }
    }

    fn refresh_channel_files(&mut self, reset: bool) {
        let (query, limit) = self.channel_files.as_ref().filter(|_| !reset).map_or(
            ("", CHANNEL_FILES_PAGE_SIZE),
            |panel| {
                (
                    panel.query.text.as_str(),
                    panel.files.len().max(CHANNEL_FILES_PAGE_SIZE),
                )
            },
        );
        match self.read_channel_files(query, limit) {
            Ok((page, artifacts)) => {
                if let Some(panel) = &mut self.channel_files
                    && !reset
                {
                    panel.replace_files(page, artifacts);
                } else {
                    self.channel_files = Some(ChannelFiles {
                        files: page.files,
                        artifacts,
                        next: page.next,
                        query: TextEdit::default(),
                        preview: None,
                    });
                }
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn read_channel_files(
        &self,
        query: &str,
        limit: usize,
    ) -> rusqlite::Result<(ChannelFilePage, Vec<Artifact>)> {
        Ok((
            self.db
                .channel_files_page(self.active, query, None, limit)?,
            self.db.artifacts(self.local_member.id, Some(self.active))?,
        ))
    }

    fn search_channel_files(&mut self) {
        let Some(panel) = &mut self.channel_files else {
            return;
        };
        match self.db.channel_files_page(
            self.active,
            &panel.query.text,
            None,
            CHANNEL_FILES_PAGE_SIZE,
        ) {
            Ok(page) => {
                panel.files = page.files;
                panel.next = page.next;
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn show_more_channel_files(&mut self) {
        let Some(panel) = &mut self.channel_files else {
            return;
        };
        let Some(cursor) = panel.next else { return };
        match self.db.channel_files_page(
            self.active,
            &panel.query.text,
            Some(cursor),
            CHANNEL_FILES_PAGE_SIZE,
        ) {
            Ok(page) => {
                panel.files.extend(page.files);
                panel.next = page.next;
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn preview_channel_file(&mut self, id: i64) {
        let Some(file) = self
            .channel_files
            .as_ref()
            .and_then(|panel| panel.files.iter().find(|file| file.attachment.id == id))
        else {
            return;
        };
        match self.load_file_preview(id, &file.attachment.name, 320.0) {
            Ok(content) => {
                self.channel_files.as_mut().unwrap().preview = Some((id, content));
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn channel_archived(&self, id: i64) -> bool {
        self.channels
            .iter()
            .any(|channel| channel.id == id && channel.archived)
    }

    fn set_channel_pinned(&mut self, id: i64, pinned: bool) {
        match self
            .db
            .set_channel_pinned(id, pinned)
            .and_then(|()| self.db.channels_as(self.local_member.id))
        {
            Ok(channels) => {
                self.channels = channels;
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn set_activity_muted(&mut self, channel: i64, muted: bool) {
        let member = self.local_member.id;
        self.error = self
            .db
            .set_activity_muted(member, channel, muted)
            .and_then(|()| {
                self.apply_notification_mutes(self.db.muted_channels(member)?);
                self.unread = self.db.unread_conversations(member)?;
                Ok(())
            })
            .err()
            .map(|error| format!("Could not change activity mute. {error}"));
    }

    fn open_agent_conversation(&mut self, member: i64) {
        self.open_direct_peer(member);
    }

    fn open_direct_peer(&mut self, member: i64) {
        let actor = self.local_member.id;
        match self
            .db
            .open_direct_conversation_between(actor, member)
            .and_then(|id| Ok((id, self.db.channels_as(actor)?)))
        {
            Ok((id, channels)) => {
                self.channels = channels;
                self.open_conversation(id, None);
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn switch_human_account(&mut self, member: i64) {
        let result = self.db.set_active_human(member).and_then(|()| {
            let local_member = self.db.member_by_id(member)?;
            let humans = self.db.human_accounts()?;
            let channels = self.db.channels_as(member)?;
            let unread = self.db.unread_conversations(member)?;
            let muted_channels = self.db.muted_channels(member)?;
            let followed_threads = self.db.followed_threads(member)?;
            let followed_tasks = self.db.followed_tasks(member)?;
            let reminders = self.db.reminders(member, self.show_finished_reminders)?;
            let artifact_notices = self.db.unread_artifact_notices(member)?;
            let unread_mentions = self.db.unread_mention_watermarks(member)?;
            Ok((
                local_member,
                humans,
                channels,
                unread,
                muted_channels,
                followed_threads,
                followed_tasks,
                reminders,
                artifact_notices,
                unread_mentions,
            ))
        });
        match result {
            Ok((
                local_member,
                humans,
                channels,
                unread,
                muted_channels,
                followed_threads,
                followed_tasks,
                reminders,
                artifact_notices,
                unread_mentions,
            )) => {
                self.local_member = local_member;
                self.humans = humans;
                if !channels.iter().any(|c| c.id == self.active)
                    && let Some(fallback) = channels
                        .iter()
                        .find(|c| c.name.eq_ignore_ascii_case("general"))
                        .or_else(|| channels.first())
                {
                    self.active = fallback.id;
                    self.thread = None;
                }
                self.channels = channels;
                self.unread = unread;
                self.apply_notification_mutes(muted_channels);
                self.followed_threads = followed_threads;
                self.followed_tasks = followed_tasks;
                self.reminders = reminders;
                self.artifact_notices = artifact_notices;
                self.unread_mentions = unread_mentions;
                self.error = None;
                self.refresh_messages();
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn create_sidebar_section(&mut self) {
        let Some(draft) = &self.new_section else {
            return;
        };
        let name = draft.text.trim();
        if !valid_channel_name(name) {
            self.error = Some("Enter a section name between 1 and 64 characters.".into());
            return;
        }
        match self
            .db
            .create_sidebar_section(name)
            .and_then(|()| self.db.sidebar_sections())
        {
            Ok(sections) => {
                self.sidebar_sections = sections;
                self.new_section = None;
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn place_channel(&mut self, id: i64, section: Option<i64>) {
        match self
            .db
            .place_channel(id, section)
            .and_then(|()| self.db.channels_as(self.local_member.id))
        {
            Ok(channels) => {
                self.channels = channels;
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn set_active_archived(&mut self, archived: bool) {
        match self
            .db
            .set_channel_archived(self.active, archived)
            .and_then(|()| self.db.channels_as(self.local_member.id))
        {
            Ok(channels) => {
                self.channels = channels;
                self.channel_action = None;
                self.pending_delete = None;
                self.message_edit = None;
                self.task_status_panel = None;
                self.channel_edits.remove(&self.active);
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn confirm_channel_delete(&mut self) {
        if self.channel_action != Some(ChannelAction::Delete) {
            return;
        }
        match self
            .db
            .delete_channel(self.local_member.id, self.active)
            .and_then(|()| self.refresh_workspace_views())
        {
            Ok(()) => self.error = None,
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn edit_channel_details(&mut self) {
        if let Some(channel) = self
            .channels
            .iter()
            .find(|channel| channel.id == self.active)
        {
            self.channel_edits
                .entry(self.active)
                .or_insert_with(|| ChannelDetailsEdit {
                    name: TextEdit::new(channel.name.clone()),
                    description: TextEdit::new(channel.description.clone()),
                });
            self.error = None;
        }
    }

    fn save_channel_details(&mut self) {
        let Some(edit) = self.channel_edits.get(&self.active) else {
            return;
        };
        let name = edit.name.text.trim();
        if !valid_channel_name(name) {
            self.error = Some("Enter a channel name between 1 and 64 characters.".into());
            return;
        }
        match self
            .db
            .update_channel(self.active, name, &edit.description.text)
            .and_then(|()| self.db.channels_as(self.local_member.id))
        {
            Ok(channels) => {
                self.channels = channels;
                self.channel_edits.remove(&self.active);
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn create_task(&mut self) {
        let title = self.task_title.text.trim();
        if title.is_empty() {
            return;
        }
        match self.db.create_task(self.active, title) {
            Ok(_) => {
                self.task_title.replace_text("");
                self.refresh_messages();
                if self.error.is_none() {
                    self.refresh_tasks();
                }
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn create_task_from_message(&mut self) {
        let Some((source, title)) = &self.task_from_message else {
            return;
        };
        let title = title.text.trim();
        if title.is_empty() {
            self.error = Some("Enter a task title.".into());
            return;
        }
        match self
            .db
            .create_task_from_message(self.active, *source, title)
        {
            Ok(_) => {
                self.task_from_message = None;
                self.refresh_tasks();
            }
            Err(error) => self.error = Some(format!("Could not create the task. {error}")),
        }
    }

    fn open_task_in_channel(&mut self, channel: i64, task: i64, tx: &mut Tx) {
        self.channel_files = None;
        self.select_channel(channel, false);
        if self.error.is_none() {
            if self.tasks.iter().any(|entry| entry.id == task) {
                self.open_linked_task(task, tx);
            } else {
                self.error = Some("That task is no longer available in this channel.".into());
            }
        }
    }

    fn open_linked_task(&mut self, id: i64, tx: &mut Tx) {
        self.channel_files = None;
        self.showing_channel_details = false;
        self.thread = None;
        self.showing_tasks = true;
        self.load_task_history(self.active, id);
        tx.scroll_into_view(format!("channel-task-{id}"));
    }

    fn set_task_done(&mut self, id: i64, done: bool) {
        let status = if done { "done" } else { "todo" };
        self.change_task_status(self.active, id, status, None);
    }

    fn show_workspace_tasks(&mut self) {
        match self.db.workspace_tasks() {
            Ok(tasks) => {
                self.profile_edit = None;
                self.members_page = None;
                self.computer_page = None;
                self.workspace_tasks = Some(WorkspaceTasks {
                    tasks,
                    query: TextEdit::default(),
                    status: None,
                    mine: false,
                    collapsed_columns: ["closed"].into(),
                    drop_target: None,
                    new_task: None,
                });
                self.draft_list = None;
                self.artifacts_page = None;
                self.saved_list = None;
                self.showing_inbox = false;
                self.search = None;
                self.task_status_panel = None;
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn create_workspace_task(&mut self, tx: &mut Tx) {
        let Some(list) = &mut self.workspace_tasks else {
            return;
        };
        let Some(form) = &list.new_task else { return };
        let title = form.title.text.trim();
        if title.is_empty() {
            self.error = Some("Enter a task title.".into());
            return;
        }
        match self.db.create_task(form.channel, title) {
            Ok(id) => {
                list.new_task = None;
                match self.db.workspace_tasks() {
                    Ok(tasks) => {
                        list.tasks = tasks;
                        list.query.replace_text("");
                        list.status = None;
                        list.collapsed_columns.remove("todo");
                        self.error = self
                            .refresh_task_follows()
                            .err()
                            .map(|error| error.to_string());
                        tx.scroll_into_view(format!("workspace-task-{id}"));
                    }
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn show_task_source(&mut self, channel: i64, id: i64, tx: &mut Tx) {
        self.reveal_message(channel, id, None, tx);
    }

    fn change_task_status(&mut self, channel: i64, id: i64, status: &str, reason: Option<&str>) {
        match self.db.set_task_status(channel, id, status, reason) {
            Ok(()) => {
                self.refresh_visible_tasks();
                if self.error.is_none()
                    && self
                        .task_status_panel
                        .as_ref()
                        .is_some_and(|panel| panel.id == id)
                {
                    self.load_task_history(channel, id);
                }
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn load_task_history(&mut self, channel: i64, id: i64) {
        let history_open = self
            .task_status_panel
            .as_ref()
            .is_some_and(|panel| panel.id == id && panel.revisions.is_some());
        let mut load = || {
            let history = self.db.task_status_history(channel, id)?;
            let revisions = history_open
                .then(|| self.db.task_revision_history(channel, id))
                .transpose()?;
            let comments = self.db.task_comments(channel, id)?;
            if let Some(last) = comments.last() {
                self.db
                    .mark_task_comments_read(self.local_member.id, id, last.id)?;
            }
            self.refresh_task_follows()?;
            Ok::<_, rusqlite::Error>((history, comments, revisions))
        };
        match load() {
            Ok((history, comments, revisions)) => {
                let comment_search = self
                    .task_status_panel
                    .as_mut()
                    .filter(|panel| panel.id == id)
                    .and_then(|panel| panel.comment_search.take());
                self.task_status_panel = Some(TaskStatusPanel {
                    id,
                    channel,
                    history,
                    revisions,
                    backlog_reason: None,
                    edit: None,
                    comments,
                    comment_search,
                    comment_change: None,
                    assignee_edit: None,
                    delete_revision: None,
                });
                self.task_comment_drafts.entry(id).or_default();
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn toggle_task_revision_history(&mut self) {
        let Some(panel) = &mut self.task_status_panel else {
            return;
        };
        if panel.revisions.is_some() {
            panel.revisions = None;
        } else {
            match self.db.task_revision_history(panel.channel, panel.id) {
                Ok(history) => {
                    panel.revisions = Some(history);
                    self.error = None;
                }
                Err(error) => self.error = Some(error.to_string()),
            }
        }
    }

    fn clear_deleted_task_panel(&mut self) {
        if let Some(panel) = self.task_status_panel.take() {
            self.task_comment_drafts.remove(&panel.id);
            self.pending_files
                .remove(&(panel.channel, DraftTarget::Task(panel.id)));
        }
    }

    fn confirm_task_delete(&mut self) {
        let Some(panel) = &mut self.task_status_panel else {
            return;
        };
        let Some(revision) = panel.delete_revision.take() else {
            return;
        };
        let (channel, task) = (panel.channel, panel.id);
        match self
            .db
            .delete_task(channel, task, self.local_member.id, revision)
        {
            Ok(true) => {
                self.clear_deleted_task_panel();
                self.refresh_visible_tasks();
            }
            Ok(false) => {
                self.refresh_visible_tasks();
                self.error = Some("The task changed or its channel was archived. Review the task before deleting it.".into());
            }
            Err(error) => self.error = Some(format!("Could not delete the task. {error}")),
        }
    }

    fn open_task_comment_search(&mut self, tx: &mut Tx) {
        if let Some(panel) = &mut self.task_status_panel {
            panel
                .comment_search
                .get_or_insert_with(TaskCommentSearch::default);
            self.error = None;
            tx.scroll_into_view("task-comment-search-query");
            tx.focus_when_shown("task-comment-search-query", true);
        }
    }

    fn run_task_comment_search(&mut self) {
        let Some(panel) = &mut self.task_status_panel else {
            return;
        };
        let Some(search) = &mut panel.comment_search else {
            return;
        };
        let query = search.query.text.trim();
        match self.db.search_task_comments(panel.channel, panel.id, query) {
            Ok(hits) => {
                search.submitted = (!query.is_empty()).then(|| query.to_owned());
                search.hits = hits;
                self.error = None;
            }
            Err(error) => self.error = Some(format!("Could not search the task. {error}")),
        }
    }

    fn refresh_task_follows(&mut self) -> rusqlite::Result<()> {
        self.followed_tasks = self.db.followed_tasks(self.local_member.id)?;
        Ok(())
    }

    fn set_task_followed(&mut self, channel: i64, task: i64, followed: bool) {
        self.error = self
            .db
            .set_task_followed(self.local_member.id, channel, task, followed)
            .and_then(|()| self.refresh_task_follows())
            .err()
            .map(|error| format!("Could not update the task subscription. {error}"));
    }

    fn open_task_comment_change(&mut self, id: i64, edit: bool, tx: &mut Tx) {
        let Some(panel) = &mut self.task_status_panel else {
            return;
        };
        let Some(comment) = panel
            .comments
            .iter()
            .find(|comment| comment.id == id && comment.author_id == self.local_member.id)
        else {
            return;
        };
        let draft = edit.then(|| TextEdit::new(&comment.body));
        self.composer_link = None;
        panel.comment_change = Some(TaskCommentChange {
            id,
            original: comment.body.clone(),
            draft,
            error: None,
        });
        if edit {
            tx.focus_when_shown("edit-task-comment-body", true);
        }
    }

    fn cancel_task_comment_change(&mut self) {
        if let Some(panel) = &mut self.task_status_panel
            && let Some(change) = panel.comment_change.take()
            && self
                .composer_link
                .as_ref()
                .is_some_and(|link| link.field == ComposerField::TaskCommentEdit(change.id))
        {
            self.composer_link = None;
        }
    }

    fn save_task_comment_change(&mut self) {
        let Some(panel) = &mut self.task_status_panel else {
            return;
        };
        let Some(change) = &mut panel.comment_change else {
            return;
        };
        let Some(comment) = panel
            .comments
            .iter()
            .find(|comment| comment.id == change.id)
        else {
            change.error = Some("This comment is no longer available.".into());
            return;
        };
        let result = if let Some(draft) = &change.draft {
            let mut body = match rich_composer::markdown(draft) {
                Ok(body) => body,
                Err(error) => {
                    change.error = Some(error.to_string());
                    return;
                }
            };
            if body.trim().is_empty() {
                if comment.attachments.is_empty() {
                    change.error = Some("Enter a comment before saving.".into());
                    return;
                }
                body = comment
                    .attachments
                    .iter()
                    .map(|file| file.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
                    .into();
            }
            self.db
                .edit_task_comment(panel.channel, panel.id, change.id, &change.original, &body)
        } else {
            self.db
                .delete_task_comment(panel.channel, panel.id, change.id, &change.original)
        };
        match result {
            Ok(true) => {
                self.cancel_task_comment_change();
                self.error = self
                    .refresh_workspace_views()
                    .err()
                    .map(|error| error.to_string());
            }
            Ok(false) => {
                change.error = Some(
                    if change.draft.is_some() {
                        "This comment changed. Copy your draft, then cancel and reopen the comment."
                    } else {
                        "This comment changed. Cancel and review it before deleting."
                    }
                    .into(),
                );
                self.error = self
                    .refresh_workspace_views()
                    .err()
                    .map(|error| error.to_string());
            }
            Err(error) => change.error = Some(error.to_string()),
        }
    }

    fn post_task_comment(&mut self, tx: &mut Tx) {
        let Some(panel) = &mut self.task_status_panel else {
            return;
        };
        let Some(draft) = self.task_comment_drafts.get_mut(&panel.id) else {
            return;
        };
        let file_key = (panel.channel, DraftTarget::Task(panel.id));
        let file_ids: Vec<_> = self
            .pending_files
            .get(&file_key)
            .into_iter()
            .flatten()
            .map(|file| file.id)
            .collect();
        let body = match rich_composer::markdown(draft) {
            Ok(body) => body,
            Err(error) => {
                self.error = Some(error.to_string());
                return;
            }
        };
        if body.trim().is_empty() && file_ids.is_empty() {
            return;
        }
        match self
            .db
            .send_task_comment_draft(panel.channel, panel.id, &body, &file_ids)
        {
            Ok(id) => {
                draft.replace_text("");
                if self.composer_link.as_ref().is_some_and(|link| {
                    link.field == ComposerField::TaskComment(panel.channel, panel.id)
                }) {
                    self.composer_link = None;
                }
                self.pending_files.remove(&file_key);
                match self.db.task_comments(panel.channel, panel.id) {
                    Ok(comments) => {
                        panel.comments = comments;
                        let updated = (|| {
                            let hits = load_task_search_hits(&self.db, panel)?;
                            if let (Some(search), Some(hits)) = (&mut panel.comment_search, hits) {
                                search.hits = hits;
                            }
                            self.db
                                .mark_task_comments_read(self.local_member.id, panel.id, id)
                        })();
                        self.error = updated
                            .and_then(|()| self.refresh_task_follows())
                            .err()
                            .map(|error| error.to_string());
                        tx.scroll_into_view(format!("task-comment-{id}"));
                    }
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
            Err(error) => self.error = Some(format!("Could not post the comment. {error}")),
        }
    }

    fn refresh_visible_tasks(&mut self) {
        if let Some(list) = &mut self.workspace_tasks {
            match self.db.workspace_tasks() {
                Ok(tasks) => {
                    list.tasks = tasks;
                    self.error = self
                        .refresh_task_follows()
                        .err()
                        .map(|error| error.to_string());
                }
                Err(error) => self.error = Some(error.to_string()),
            }
        } else {
            self.refresh_tasks();
        }
        if self.error.is_none()
            && let Some(panel) = &mut self.task_status_panel
            && panel.revisions.is_some()
        {
            match self.db.task_revision_history(panel.channel, panel.id) {
                Ok(history) => panel.revisions = Some(history),
                Err(error) => self.error = Some(error.to_string()),
            }
        }
    }

    fn assign_task_to_me(&mut self, channel: i64, id: i64, assigned: bool) {
        match self.db.set_task_assigned_to_me(channel, id, assigned) {
            Ok(()) => self.refresh_visible_tasks(),
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn select_task_assignee(&mut self, assignee: Option<i64>) {
        let Some(panel) = &self.task_status_panel else {
            return;
        };
        let Some(edit) = &panel.assignee_edit else {
            return;
        };
        let (channel, id) = (panel.channel, panel.id);
        let assignment = TaskAssignment {
            expected_assignee: edit.expected_assignee,
            expected_revision: Some(edit.expected_revision),
            assignee,
            reason: Some(&edit.reason.text),
        };
        match self.db.update_task_assignment(channel, id, assignment) {
            Ok(true) => {
                if let Some(panel) = &mut self.task_status_panel {
                    panel.assignee_edit = None;
                }
                self.refresh_visible_tasks();
            }
            Ok(false) => {
                self.refresh_visible_tasks();
                let latest = self
                    .workspace_tasks
                    .as_ref()
                    .map_or(&self.tasks, |list| &list.tasks)
                    .iter()
                    .find(|task| task.channel_id == channel && task.id == id);
                if let Some(latest) = latest
                    && let Some(edit) = self
                        .task_status_panel
                        .as_mut()
                        .and_then(|panel| panel.assignee_edit.as_mut())
                {
                    edit.expected_assignee = latest.assignee.as_ref().map(|member| member.id);
                    edit.expected_revision = latest.revision;
                    edit.error = Some("The task changed. Review the current assignment and choose an assignee again.".into());
                } else {
                    self.error = Some("The assignment could not be saved.".into());
                }
            }
            Err(error) => {
                if let Some(edit) = self
                    .task_status_panel
                    .as_mut()
                    .and_then(|panel| panel.assignee_edit.as_mut())
                {
                    edit.error = Some(error.to_string());
                }
            }
        }
    }

    fn save_task_details(&mut self) {
        let Some(panel) = &mut self.task_status_panel else {
            return;
        };
        let Some(edit) = &mut panel.edit else { return };
        let title = edit.title.text.trim();
        if title.is_empty() || title.contains(['\n', '\r']) {
            edit.error = Some("Enter a task title on one line.".into());
            return;
        }
        match self.db.update_task_details(
            panel.channel, panel.id,
            (&edit.original_title, &edit.original_description),
            (title, &edit.description.text),
        ) {
            Ok(true) => {
                panel.edit = None;
                self.refresh_visible_tasks();
            }
            Ok(false) => edit.error = Some("The task changed or its channel was archived. Close and reopen the task to reload it.".into()),
            Err(error) => edit.error = Some(error.to_string()),
        }
    }

    fn choose_task_status(&mut self, channel: i64, id: i64, status: &str, tx: &mut Tx) {
        if self.channel_archived(channel) {
            return;
        }
        let tasks = self
            .workspace_tasks
            .as_ref()
            .map_or(&self.tasks, |list| &list.tasks);
        let Some(task) = tasks
            .iter()
            .find(|task| task.id == id && task.channel_id == channel)
        else {
            return;
        };
        if task.status == status {
            return;
        }
        if status == "backlog" {
            if !self
                .task_status_panel
                .as_ref()
                .is_some_and(|panel| panel.id == id)
            {
                self.load_task_history(channel, id);
            }
            if let Some(panel) = self
                .task_status_panel
                .as_mut()
                .filter(|panel| panel.id == id)
            {
                panel.backlog_reason = Some(TextEdit::default());
                tx.focus_when_shown("task-backlog-reason", true);
                tx.scroll_into_view("task-backlog-reason");
            }
        } else {
            self.change_task_status(channel, id, status, None);
        }
    }

    fn confirm_task_backlog(&mut self) {
        if let Some(panel) = &self.task_status_panel
            && let Some(reason) = &panel.backlog_reason
        {
            let reason = reason.text.clone();
            self.change_task_status(panel.channel, panel.id, "backlog", Some(&reason));
        }
    }

    fn refresh_tasks(&mut self) {
        match self.db.tasks(self.active) {
            Ok(tasks) => {
                self.tasks = tasks;
                self.error = self
                    .refresh_task_follows()
                    .err()
                    .map(|error| error.to_string());
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn open_search(&mut self, all_channels: bool, tx: &mut Tx) {
        self.open_scoped_search((!all_channels).then_some(self.active), None, tx);
    }

    fn open_scoped_search(&mut self, channel: Option<i64>, thread: Option<i64>, tx: &mut Tx) {
        self.search = Some(ChannelSearch {
            result_limit: SEARCH_PAGE_SIZE,
            channel,
            thread,
            ..ChannelSearch::default()
        });
        self.error = None;
        tx.focus_when_shown("search-query", true);
    }

    fn clear_directory_navigation(&mut self) {
        self.profile_edit = None;
        self.agent_profile_edit = None;
        self.runtime_edit = None;
        self.workspace_tasks = None;
        self.task_status_panel = None;
        self.draft_list = None;
        self.artifacts_page = None;
        self.saved_list = None;
        self.showing_inbox = false;
        self.search = None;
        self.members_page = None;
        self.computer_page = None;
    }

    fn open_profile(&mut self, tx: &mut Tx) {
        self.search = None;
        self.members_page = None;
        self.computer_page = None;
        self.profile_edit = Some(TextEdit::new(self.local_member.display_name.clone()));
        self.error = None;
        tx.focus_when_shown("profile-display-name", true);
    }

    fn save_profile(&mut self) {
        let Some(draft) = &self.profile_edit else {
            return;
        };
        let name = draft.text.trim();
        if !valid_channel_name(name) {
            self.error = Some("Enter a display name between 1 and 64 characters.".into());
            return;
        }
        let actor = self.local_member.id;
        let saved = self
            .db
            .update_human_profile(actor, Some(name), None, None)
            .map_err(|error| error.to_string())
            .and_then(|()| {
                Ok((
                    self.db.member_by_id(actor).map_err(|e| e.to_string())?,
                    self.db.human_accounts().map_err(|e| e.to_string())?,
                ))
            });
        match saved {
            Ok((member, humans)) => {
                self.local_member = member;
                self.humans = humans;
                self.profile_edit = None;
                self.refresh_messages();
                if self.error.is_none() {
                    self.refresh_visible_tasks();
                }
                if self.error.is_none()
                    && let Some(panel) = &mut self.task_status_panel
                {
                    match self.db.task_comments(panel.channel, panel.id) {
                        Ok(comments) => panel.comments = comments,
                        Err(error) => self.error = Some(error.to_string()),
                    }
                }
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn set_send_with_modifier(&mut self, enabled: bool) {
        self.error = match self.db.set_send_with_modifier(enabled) {
            Ok(()) => {
                self.send_with_modifier = enabled;
                None
            }
            Err(error) => Some(format!("Could not save the send shortcut. {error}")),
        };
    }

    fn edit_agent_runtime(&mut self, member: i64) {
        match self.db.agent_runtime_config(member) {
            Ok(config) => {
                let config = config.unwrap_or_default();
                let runtime_kind = if config.runtime_kind.is_empty() {
                    "custom".to_owned()
                } else {
                    config.runtime_kind
                };
                self.agent_profile_edit = None;
                self.runtime_edit = Some(AgentRuntimeEdit {
                    member,
                    runtime_kind,
                    model: TextEdit::new(config.model),
                    program: TextEdit::new(config.program),
                    arguments: TextEdit::new(config.arguments),
                    directory: TextEdit::new(config.directory),
                    wake_on_direct: config.wake_on_direct,
                    wake_on_mention: config.wake_on_mention,
                    wake_on_assignment: config.wake_on_assignment,
                    wake_on_thread_reply: config.wake_on_thread_reply,
                    wake_on_task_comment: config.wake_on_task_comment,
                    wake_on_reminder: config.wake_on_reminder,
                    wake_on_artifact: config.wake_on_artifact,
                    log: None,
                });
                self.error = None;
            }
            Err(error) => {
                self.error = Some(format!("Could not load the runtime settings. {error}"))
            }
        }
    }

    fn edit_agent_profile(&mut self, member: Option<i64>, tx: &mut Tx) {
        self.agent_profile_edit = if let Some(member) = member {
            let Some(agent) = self.agents.iter().find(|agent| agent.member.id == member) else {
                return;
            };
            Some(AgentProfileEdit {
                original: Some(agent.clone()),
                handle: TextEdit::new(agent.handle.clone()),
                name: TextEdit::new(agent.member.display_name.clone()),
                description: TextEdit::new(agent.description.clone()),
            })
        } else {
            Some(AgentProfileEdit::default())
        };
        self.runtime_edit = None;
        self.error = None;
        tx.focus_when_shown(
            if member.is_some() {
                "agent-profile-name"
            } else {
                "agent-profile-handle"
            },
            true,
        );
    }

    fn save_agent_profile(&mut self) {
        let Some(edit) = &self.agent_profile_edit else {
            return;
        };
        let result = if let Some(original) = &edit.original {
            let name = edit.name.text.trim();
            let description = edit.description.text.trim();
            self.db.update_agent_profile(
                original.member.id,
                (name != original.member.display_name).then_some(name),
                (description != original.description).then_some(description),
            )
        } else {
            self.db
                .register_agent_with_description(
                    edit.handle.text.trim(),
                    &edit.name.text,
                    &edit.description.text,
                )
                .map(|_| ())
        };
        match result {
            Ok(()) => {
                self.agent_profile_edit = None;
                self.error = self.refresh_workspace_views().err().map(|error| {
                    format!("Saved the profile. Could not refresh the workspace. {error}")
                });
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn save_agent_runtime(&mut self) {
        let Some(edit) = &self.runtime_edit else {
            return;
        };
        let config = RuntimeConfig {
            runtime_kind: edit.runtime_kind.clone(),
            model: edit.model.text.trim().to_owned(),
            program: edit.program.text.trim().to_owned(),
            directory: edit.directory.text.trim().to_owned(),
            arguments: edit.arguments.text.clone(),
            wake_on_direct: edit.wake_on_direct,
            wake_on_mention: edit.wake_on_mention,
            wake_on_assignment: edit.wake_on_assignment,
            wake_on_thread_reply: edit.wake_on_thread_reply,
            wake_on_task_comment: edit.wake_on_task_comment,
            wake_on_reminder: edit.wake_on_reminder,
            wake_on_artifact: edit.wake_on_artifact,
        };
        if config.program.is_empty() {
            self.error = Some("Enter a runtime executable.".into());
            return;
        }
        match self.db.save_agent_runtime(edit.member, &config) {
            Ok(()) => {
                self.runtime_edit = None;
                self.error = None;
                self.refresh_computer_runtimes();
            }
            Err(error) => {
                self.error = Some(format!("Could not save the runtime settings. {error}"))
            }
        }
    }

    fn start_agent_worker(&mut self, member: i64) {
        match self.launch_agent_worker(member, true) {
            Ok(_) => self.error = None,
            Err(error) => self.error = Some(format!("Could not start the worker. {error}")),
        }
        self.refresh_computer_runtimes();
    }

    fn launch_agent_worker(
        &mut self,
        member: i64,
        manual: bool,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        if self.workers.contains_key(&member) {
            return Ok(false);
        }
        let agent = self
            .agents
            .iter()
            .find(|agent| agent.member.id == member)
            .ok_or("This agent is unavailable.")?;
        let path = self
            .db
            .file_path()
            .ok_or("This workspace has no file path.")?;
        let lease = WorkerLease::reserve(path, member)?;
        let config = self
            .db
            .agent_runtime_config(member)?
            .ok_or("Save an executable in Runtime settings first.")?;
        if manual {
            self.db.set_agent_wake_paused(member, false)?;
        }
        let event = self.db.pending_agent_wakes(Some(member))?.pop();
        if !manual && event.is_none() {
            return Ok(false);
        }
        let cli = self.worker_cli()?;
        let worker = lease.start(&config, path, &agent.handle, &cli, event)?;
        self.workers.insert(member, worker);
        self.worker_status.insert(member, "Running".into());
        Ok(true)
    }

    fn worker_cli(&self) -> Result<PathBuf, Box<dyn std::error::Error>> {
        #[cfg(test)]
        if let Some(cli) = &self.test_worker_cli {
            return Ok(cli.clone());
        }
        let cli_name = format!("raft{}", std::env::consts::EXE_SUFFIX);
        let cli = std::env::current_exe()?.with_file_name(cli_name);
        if !cli.is_file() {
            return Err(format!(
                "The Rust CLI must be installed next to the desktop app. Expected {}.",
                cli.display()
            )
            .into());
        }
        Ok(cli)
    }

    fn poll_agent_wakes(&mut self) -> bool {
        let Ok(pending) = self.db.pending_agent_wakes(None) else {
            return false;
        };
        let mut changed = false;
        for wake in pending {
            match self.launch_agent_worker(wake.member, false) {
                Ok(started) => changed |= started,
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock) => {}
                Err(error) => {
                    let status = match self.db.pause_failed_agent_wake(&wake) {
                        Ok(false) => continue,
                        Ok(true) => {
                            changed = true;
                            format!("Wakeup paused. {error}")
                        }
                        Err(pause_error) => {
                            format!("Could not pause after a failed wakeup. {error} {pause_error}")
                        }
                    };
                    changed |= self.worker_status.get(&wake.member) != Some(&status);
                    self.worker_status.insert(wake.member, status);
                }
            }
        }
        changed
    }

    fn stop_agent_worker(&mut self, member: i64) {
        let Some(worker) = self.workers.get_mut(&member) else {
            return;
        };
        match worker.stop() {
            Ok(()) => {
                let paused = self.db.set_agent_wake_paused(member, true);
                self.workers.remove(&member);
                self.worker_status.insert(member, "Stopped".into());
                self.error = paused
                    .err()
                    .map(|error| format!("Could not pause wakeups. {error}"));
            }
            Err(error) => self.error = Some(format!("Could not stop the worker. {error}")),
        }
        self.refresh_computer_runtimes();
    }

    fn poll_workers(&mut self) -> bool {
        let count = self.workers.len();
        self.workers
            .retain(|member, worker| match worker.try_wait() {
                Ok(Some(status)) => {
                    let mut paused = false;
                    if let Some(event) = &worker.wake {
                        let result = if status.success() {
                            self.db.complete_agent_wake(event).map(|()| false)
                        } else {
                            self.db.pause_failed_agent_wake(event)
                        };
                        match result {
                            Ok(value) => paused = value,
                            Err(error) => {
                                self.worker_status.insert(
                                    *member,
                                    format!("Could not update wakeup progress. {error}"),
                                );
                                return true;
                            }
                        }
                    }
                    self.worker_status.insert(
                        *member,
                        if status.success() {
                            "Finished".into()
                        } else if paused {
                            format!("Wakeup paused ({status})")
                        } else {
                            format!("Exited ({status})")
                        },
                    );
                    false
                }
                _ => true,
            });
        self.workers.len() != count
    }

    fn load_worker_log(&self, member: i64) -> std::io::Result<String> {
        let log = self
            .db
            .file_path()
            .map(|path| worker_log_tail(path, member))
            .transpose()?
            .flatten()
            .unwrap_or_default();
        Ok(log)
    }

    fn read_agent_log(&mut self) {
        let Some(member) = self.runtime_edit.as_ref().map(|edit| edit.member) else {
            return;
        };
        match self.load_worker_log(member) {
            Ok(log) => {
                self.runtime_edit.as_mut().unwrap().log = Some(log);
                self.error = None;
            }
            Err(error) => self.error = Some(format!("Could not open the worker log. {error}")),
        }
    }

    fn set_search_scope(&mut self, channel: Option<i64>) {
        if let Some(search) = &mut self.search {
            search.channel = channel;
            search.thread = None;
            search.picker = None;
            self.run_search();
        }
    }

    fn set_search_sender(&mut self, sender: Option<i64>) {
        if let Some(search) = &mut self.search {
            search.sender = sender;
            search.picker = None;
            self.run_search();
        }
    }

    fn set_search_sort(&mut self, sort: SearchSort) {
        if let Some(search) = &mut self.search {
            search.sort = sort;
            self.run_search();
        }
    }

    fn toggle_search_picker(&mut self, picker: SearchPicker) {
        if let Some(search) = &mut self.search {
            search.picker = (search.picker != Some(picker)).then_some(picker);
        }
    }

    fn apply_search_dates(&mut self) {
        if let Some(search) = &mut self.search {
            match SearchDates::parse(&search.after.text, &search.before.text) {
                Ok(dates) => {
                    search.dates = dates;
                    search.picker = None;
                    self.run_search();
                }
                Err(error) => self.error = Some(error),
            }
        }
    }

    fn clear_search_dates(&mut self) {
        if let Some(search) = &mut self.search {
            search.after.clear();
            search.before.clear();
            self.apply_search_dates();
        }
    }

    fn run_search(&mut self) {
        let Some(search) = &mut self.search else {
            return;
        };
        let query = search.query.text.trim();
        if query.is_empty()
            && search.channel.is_none()
            && search.sender.is_none()
            && search.dates.is_empty()
        {
            search.submitted = None;
            search.hits = None;
            search.has_more = false;
            self.error = None;
            return;
        }
        match search.results(&self.db, self.local_member.id, query, SEARCH_PAGE_SIZE) {
            Ok(hits) => {
                search.submitted = Some(query.to_owned());
                search.result_limit = SEARCH_PAGE_SIZE;
                search.set_results(hits);
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn show_more_search_results(&mut self) {
        let Some(search) = &mut self.search else {
            return;
        };
        let Some(query) = search.submitted.as_deref().filter(|_| search.has_more) else {
            return;
        };
        let limit = search.result_limit.saturating_add(SEARCH_PAGE_SIZE);
        match search.results(&self.db, self.local_member.id, query, limit) {
            Ok(page) => {
                search.result_limit = limit;
                search.set_results(page);
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn reveal_message(&mut self, channel: i64, id: i64, parent: Option<i64>, tx: &mut Tx) {
        self.channel_files = None;
        self.select_channel(channel, false);
        if self.error.is_some() {
            return;
        }
        self.showing_channel_details = false;
        let found = (|| -> rusqlite::Result<bool> {
            if let Some(root) = parent {
                self.load_thread(root, HistorySlice::Latest)?;
            } else {
                self.thread = None;
                self.showing_tasks = false;
            }
            let page = if parent.is_some() {
                &self.replies
            } else {
                &self.messages
            };
            if !page
                .iter()
                .any(|message| message.id == id && !message.deleted)
            {
                let slice = HistorySlice::Through(id);
                let page = self
                    .db
                    .history_page(channel, parent, slice, HISTORY_PAGE_SIZE)?;
                if !page
                    .messages
                    .iter()
                    .any(|message| message.id == id && !message.deleted)
                {
                    return Ok(false);
                }
                self.set_history(parent, slice, page);
            }
            let messages = if parent.is_some() {
                &self.replies
            } else {
                &self.messages
            };
            let through = messages.last().map_or(id, |message| message.id);
            self.db
                .mark_read(self.local_member.id, channel, parent, through)?;
            self.refresh_thread_activity()?;
            Ok(true)
        })();
        match found {
            Ok(true) => self.scroll_history_to(parent, id, tx),
            Ok(false) | Err(rusqlite::Error::QueryReturnedNoRows) => {
                self.error = Some("That message is no longer available.".into());
                return;
            }
            Err(error) => {
                self.error = Some(error.to_string());
                return;
            }
        }
        self.search = None;
        self.error = None;
    }
}

fn is_preview_image(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"\xff\xd8\xff")
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
}

fn label(value: impl Into<String>, color: Color) -> El {
    text(value.into()).font(type_::BODY).color(color)
}

fn valid_channel_name(name: &str) -> bool {
    !name.is_empty() && name.chars().count() <= 64 && !name.contains(char::is_control)
}

fn load_attachment_files(
    paths: &[PathBuf],
    existing_count: usize,
    mut total: usize,
) -> std::io::Result<Vec<PendingAttachment>> {
    if paths.len() > ATTACHMENT_COUNT.saturating_sub(existing_count) {
        return Err(std::io::Error::other("Attach up to 8 files."));
    }
    let mut staged = Vec::with_capacity(paths.len());
    for path in paths {
        let file = PendingAttachment::read(path, ATTACHMENT_TOTAL.saturating_sub(total))?;
        total += file.bytes.len();
        staged.push(file);
    }
    Ok(staged)
}

fn pick_attachment_files() -> Option<Vec<PathBuf>> {
    rfd::FileDialog::new()
        .set_title("Attach files")
        .pick_files()
}

fn draft_attachment_row(
    key: impl Into<String>,
    channel: i64,
    target: DraftTarget,
    file: &DraftAttachment,
) -> El {
    let id = file.id;
    row()
        .gap(8.0)
        .items_center()
        .child(
            label(file.name.clone(), ink())
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        )
        .child(button(key, "Remove", move |s| {
            s.remove_draft_attachment(channel, target, id)
        }))
}

fn attachment_actions(
    s: &State,
    key: String,
    attachment: &workspace::Attachment,
    writable: bool,
) -> El {
    let id = attachment.id;
    let name = attachment.name.clone();
    let preview_name = name.clone();
    let artifact_key = format!("{key}-artifact");
    let mut actions = row()
        .gap(6.0)
        .flex_wrap()
        .child(
            button_face(format!("{key}-preview"), &name)
                .label(format!("Preview {name}"))
                .on_press_tx(move |s: &mut State, tx| s.open_posted_preview(id, &preview_name, tx)),
        )
        .child(button(key, &format!("Save {name}"), move |s| {
            s.export_attachment(id, &name)
        }));
    if let Some(action) = desktop_artifacts::attachment_action(s, artifact_key, id, writable) {
        actions = actions.child(action);
    }
    actions
}

fn button(key: impl Into<String>, title: &str, action: impl Fn(&mut State) + 'static) -> El {
    button_face(key, title).on_press(action)
}

fn button_face(key: impl Into<String>, title: &str) -> El {
    button_face_with_font(key, title, type_::BODY)
}

fn button_face_with_font(key: impl Into<String>, title: &str, font: rune::tok::TextStyle) -> El {
    row()
        .key(key)
        .role("button")
        .label(title)
        .focusable(true)
        .h(32.0)
        .px(10.0)
        .items_center()
        .radius(6.0)
        .hover_fill(line())
        .child(label(title, ink()).font(font).min_w(0.0).truncate())
}

fn composer(s: &State, parent: Option<i64>, placeholder: &str) -> El {
    if s.channel_archived(s.active) {
        let notice = row()
            .items_center()
            .gap(8.0)
            .child(label("This channel is archived.", muted()));
        return if parent.is_none() {
            notice.child(button("unarchive-channel-footer", "Unarchive", |s| {
                s.set_active_archived(false)
            }))
        } else {
            notice
        };
    }
    let name = if parent.is_some() { "reply" } else { "message" };
    let channel = s.active;
    let target = DraftTarget::Conversation(parent);
    let reference_editor = ComposerField::Draft(channel, parent);
    let input_key = format!("{name}-{}", parent.unwrap_or(channel));
    let as_task = parent.is_none() && s.task_composers.contains(&channel);
    let placeholder = if as_task {
        format!("{placeholder} as a task")
    } else {
        placeholder.to_owned()
    };
    let mut editor = row()
        .gap(8.0)
        .padding(8.0)
        .items_center()
        .border(1.0, line())
        .radius(8.0)
        .child(
            text_input(&s.drafts[&(channel, parent)], s.message_composer_font())
                .key(input_key.clone())
                .label(placeholder.clone())
                .placeholder(placeholder, muted())
                .grow(1.0)
                .min_w(0.0)
                .min_h(34.0)
                .max_h(144.0)
                .px(8.0)
                .color(ink())
                .on_edit(move |s: &mut State| s.drafts.entry((channel, parent)).or_default())
                .on_input_change(move |s: &mut State, _| {
                    s.reference_navigation = None;
                    s.persist_draft(channel, parent);
                })
                .on_input_key({
                    let input_key = input_key.clone();
                    move |s: &mut State, ev, tx| {
                        if parent.is_some_and(|root| s.thread_search_key(root, ev, tx)) {
                            return true;
                        }
                        if s.reference_key(reference_editor, ev) {
                            return true;
                        }
                        if let Some(format) = Format::shortcut(ev) {
                            s.apply_composer_format(reference_editor, format, &input_key, tx);
                            return true;
                        }
                        match composer_enter(ev, tx, s.send_with_modifier, parent.is_none()) {
                            Some(ComposerEnter::Newline) => {
                                s.draft_mut(parent).insert("\n");
                                s.reference_navigation = None;
                                s.persist_draft(channel, parent);
                            }
                            Some(ComposerEnter::Send { as_task }) => s.send(parent, as_task),
                            Some(ComposerEnter::Ignore) => (),
                            None => return false,
                        }
                        true
                    }
                })
                .on_submit(move |s: &mut State, _| s.send(parent, false)),
        )
        .child(button(format!("attach-{name}"), "Attach", move |s| {
            if let Some(paths) = pick_attachment_files() {
                s.attach_files(channel, target, &paths);
            }
        }));
    if parent.is_none() {
        editor = editor.child(
            button_face("composer-as-task", "As task")
                .role("checkbox")
                .checked(as_task)
                .fill(if as_task {
                    selected_color()
                } else {
                    Color::TRANSPARENT
                })
                .on_press_tx(move |s: &mut State, tx| {
                    if !s.task_composers.remove(&channel) {
                        s.task_composers.insert(channel);
                    }
                    tx.focus_when_shown(input_key.clone(), false);
                }),
        );
    }
    let editor = editor.child(
        button(
            format!("send-{name}"),
            if as_task { "Send as task" } else { "Send" },
            move |s| s.send(parent, false),
        )
        .border(1.0, line()),
    );
    let mut composer = col()
        .key(format!("composer-{name}"))
        .gap(4.0)
        .on_drop_files(move |s: &mut State, paths, _| s.attach_files(channel, target, paths));
    if let Some(quote) = s.pending_quotes.get(&(channel, parent)) {
        composer = composer.child(desktop_quotes::pending(s, channel, parent, quote));
    }
    let preview = s.composer_previews.contains(&(channel, parent));
    composer = composer.child(formatting_toolbar(
        &format!("{name}-{channel}"),
        format!("{name}-{}", parent.unwrap_or(channel)),
        preview,
        reference_editor,
        &s.drafts[&(channel, parent)],
        move |s| {
            if !s.composer_previews.remove(&(channel, parent)) {
                s.composer_previews.insert((channel, parent));
            }
        },
    ));
    if let Some(link) = &s.composer_link
        && link.field == reference_editor
    {
        composer = composer.child(composer_link_form(link));
    }
    if preview
        && let Ok(draft) = rich_composer::markdown(&s.drafts[&(channel, parent)])
        && !draft.trim().is_empty()
    {
        composer = composer.child(composer_preview(s, format!("preview-body-{name}"), &draft));
    }
    if let Some(files) = s.pending_files.get(&(channel, target)) {
        for file in files {
            composer = composer.child(draft_attachment_row(
                format!("remove-{name}-attachment-{}", file.id),
                channel,
                target,
                file,
            ));
        }
    }
    if let Some(menu) = reference_menu(s, reference_editor) {
        composer = composer.child(menu);
    }
    if s.send_with_modifier {
        composer = composer.child(label(format!("{MODIFIER_ENTER} to send"), muted()));
    }
    composer.child(editor)
}

fn reference_menu(s: &State, editor: ComposerField) -> Option<El> {
    let (query, suggestions, selected) = s.reference_suggestions(editor)?;
    let label = match query.kind {
        QueryKind::Agent => "Agent suggestions",
        QueryKind::Channel => "Channel suggestions",
        QueryKind::Task => "Task suggestions",
        QueryKind::Artifact => "Artifact suggestions",
    };
    let mut menu = col()
        .key("composer-reference-suggestions")
        .role("group")
        .label(label)
        .padding(4.0)
        .gap(2.0)
        .fill(paper())
        .border(1.0, line())
        .radius(6.0);
    for (index, suggestion) in suggestions.into_iter().enumerate() {
        let value = suggestion.value();
        let query = query.clone();
        let option = button(suggestion.key(), &suggestion.label(), move |s| {
            s.insert_reference(editor, query.clone(), &value)
        })
        .keyboard_focus_only()
        .preserve_focus_on_press(true)
        .fill(if selected == index {
            selected_color()
        } else {
            Color::TRANSPARENT
        });
        menu = menu.child(option);
    }
    Some(menu)
}

fn formatting_toolbar(
    key: &str,
    input: String,
    preview: bool,
    field: ComposerField,
    edit: &TextEdit,
    toggle_preview: impl Fn(&mut State) + 'static,
) -> El {
    formatting_tools(key, input, field, edit).child(
        button(format!("preview-{key}"), "Preview", toggle_preview)
            .keyboard_focus_only()
            .preserve_focus_on_press(true)
            .role("checkbox")
            .checked(preview)
            .fill(if preview {
                selected_color()
            } else {
                Color::TRANSPARENT
            }),
    )
}

fn formatting_tools(key: &str, input: String, field: ComposerField, edit: &TextEdit) -> El {
    let mut toolbar = row().gap(2.0).scroll_x();
    for (name, glyph, format) in [
        ("Bold", "B", Format::Bold),
        ("Italic", "I", Format::Italic),
        ("Strikethrough", "S", Format::Strike),
        ("Inline code", "Code", Format::Code),
        ("Bulleted list", "List", Format::List),
        ("Block quote", "Quote", Format::Quote),
        ("Link", "Link", Format::Link),
    ] {
        let input = input.clone();
        let mut control = button_face(format!("format-{key}-{name}"), glyph)
            .label(name)
            .keyboard_focus_only()
            .preserve_focus_on_press(true)
            .on_press_tx(move |s: &mut State, tx| {
                s.apply_composer_format(field, format, &input, tx);
            });
        if edit.is_rich() {
            let active = format.active(edit);
            if format != Format::Link {
                control = control.role("checkbox").checked(active);
            }
            if active {
                control = control.fill(selected_color());
            }
        }
        toolbar = toolbar.child(control);
    }
    let rich = edit.is_rich();
    toolbar.child(
        button_face(
            format!("rich-text-{key}"),
            if rich { "Markdown" } else { "Rich text" },
        )
        .keyboard_focus_only()
        .preserve_focus_on_press(true)
        .on_press_tx(move |s: &mut State, tx| {
            s.toggle_composer_mode(field);
            tx.focus_when_shown(input.clone(), false);
        }),
    )
}

fn composer_link_form(link: &ComposerLink) -> El {
    let mut form = row()
        .gap(6.0)
        .child(
            text_input(&link.url, type_::BODY)
                .key("composer-link-url")
                .label("Link URL")
                .placeholder("https://", muted())
                .color(ink())
                .single_line()
                .min_w(0.0)
                .min_h(32.0)
                .grow(1.0)
                .px(8.0)
                .border(1.0, line())
                .on_edit(|s: &mut State| &mut s.composer_link.as_mut().unwrap().url)
                .on_submit(|s: &mut State, tx| s.finish_composer_link(false, tx)),
        )
        .child(
            button_face("apply-composer-link", "Apply")
                .on_press_tx(|s: &mut State, tx| s.finish_composer_link(false, tx)),
        )
        .child(
            button_face("cancel-composer-link", "Cancel").on_press_tx(|s: &mut State, tx| {
                if let Some(link) = s.composer_link.take() {
                    tx.focus_when_shown(link.input, false);
                }
            }),
        );
    if link.range.0 != link.range.1 {
        form = form.child(
            button_face("remove-composer-link", "Unlink")
                .on_press_tx(|s: &mut State, tx| s.finish_composer_link(true, tx)),
        );
    }
    let pane = col().gap(4.0).child(form);
    if let Some(error) = &link.error {
        pane.child(label(error, ink()))
    } else {
        pane
    }
}

fn composer_preview(s: &State, key: impl Into<String>, body: &str) -> El {
    col()
        .key(key)
        .role("region")
        .label("Message preview")
        .max_h(104.0)
        .scroll(ScrollSpec::default())
        .padding(8.0)
        .border(1.0, line())
        .radius(6.0)
        .child(markdown_body(s, s.active, body))
}

fn markdown_body(s: &State, channel: i64, body: &str) -> El {
    let font = s.message_body_font();
    let mut style = MarkdownStyle::neutral(desktop_theme::is_dark())
        .text(ink())
        .body_font(font)
        .code_block_font(font.mono())
        .paragraph_margin(0.0, 0.0);
    for (level, extra) in [(1, 6.0), (2, 4.0), (3, 2.0), (4, 1.0)] {
        style = style.heading_font(
            level,
            rune::tok::TextStyle {
                size: font.size + extra,
                line_height: font.line_height + extra,
                weight: 600.0,
                ..font
            },
        );
    }
    Markdown::new(references::linkify(body, channel, &s.agents, &s.channels))
        .hard_breaks(true)
        .selectable(true)
        .on_link_tx(State::open_message_link)
        .render(&style)
        .min_w(0.0)
}

fn message_body(s: &State, mut item: El, message: &Message, in_timeline: bool) -> El {
    if let Some(bundle) = &message.forwarded_bundle {
        return item.child(desktop_forward_bundles::bundle_content(
            s,
            message,
            bundle,
            in_timeline,
        ));
    }
    let filenames = message
        .attachments
        .iter()
        .map(|file| file.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if message.body != filenames || message.attachments.is_empty() {
        item = item.child(
            desktop_quotes::message_content(s, message, in_timeline)
                .key(format!("message-body-{in_timeline}-{}", message.id)),
        );
    }
    for attachment in &message.attachments {
        item = item.child(attachment_actions(
            s,
            format!("export-{in_timeline}-{}", attachment.id),
            attachment,
            !s.channel_archived(s.active),
        ));
    }
    item
}

fn message_reactions(s: &State, m: &Message, in_timeline: bool, archived: bool) -> El {
    let id = m.id;
    let opened = s.reaction_picker == Some((id, in_timeline));
    let mut controls = col().gap(4.0);
    for group in m.reactions.chunks(4) {
        let mut chips = row().gap(4.0);
        for reaction in group {
            let (emoji, title) = reaction.display();
            let names = reaction.attribution();
            let selected = reaction
                .members
                .iter()
                .any(|member| member.id == s.local_member.id);
            let count = reaction.count();
            let face = format!("{emoji} {count}");
            let chip = if archived {
                label(&face, ink())
                    .label(format!("{title} reaction"))
                    .help(&names)
            } else {
                let key = reaction.key.clone();
                let action = if selected { "remove" } else { "add" };
                button(
                    format!("{action}-reaction-{in_timeline}-{id}-{key}"),
                    &face,
                    move |s| s.set_reaction(id, &key, !selected),
                )
                .label(format!(
                    "{} {title} reaction",
                    if selected { "Remove" } else { "Add" }
                ))
                .description(&names)
                .help(&names)
                .fill(if selected {
                    selected_color()
                } else {
                    Color::TRANSPARENT
                })
            };
            chips = chips.child(chip);
        }
        controls = controls.child(chips);
    }
    if !archived {
        let mut actions = row().gap(8.0).child(
            button(format!("react-{in_timeline}-{id}"), "React", move |s| {
                s.reaction_picker = (!opened).then_some((id, in_timeline));
            })
            .expanded(opened),
        );
        if m.forwarded_bundle.is_none() {
            actions = actions.child(forward_button(s, id, in_timeline));
        }
        if in_timeline {
            let title = m.body.clone();
            actions = actions.child(
                button_face(format!("task-from-message-{id}"), "Create task").on_press_tx(
                    move |s: &mut State, tx| {
                        s.task_from_message = Some((id, TextEdit::new(title.clone())));
                        s.error = None;
                        tx.scroll_into_view("save-task-from-message");
                        tx.focus_when_shown("task-from-message-title", true);
                    },
                ),
            );
        }
        controls = controls.child(actions);
        if opened {
            for group in QUICK_REACTIONS.chunks(4) {
                let mut choices = row().gap(4.0);
                for &(key, emoji, title) in group {
                    let selected = m.reactions.iter().any(|reaction| {
                        reaction.key == key
                            && reaction
                                .members
                                .iter()
                                .any(|member| member.id == s.local_member.id)
                    });
                    choices = choices.child(
                        button(
                            format!("choose-reaction-{in_timeline}-{id}-{key}"),
                            emoji,
                            move |s| s.set_reaction(id, key, !selected),
                        )
                        .role("checkbox")
                        .label(title)
                        .checked(selected)
                        .fill(if selected {
                            selected_color()
                        } else {
                            Color::TRANSPARENT
                        }),
                    );
                }
                controls = controls.child(choices);
            }
        }
    }
    controls
}

fn forward_button(s: &State, id: i64, in_timeline: bool) -> El {
    button_face(format!("forward-{in_timeline}-{id}"), "Forward")
        .on_press_tx(move |s: &mut State, tx| {
            s.forward = Some(ForwardMessage {
                id,
                in_timeline,
                targets: Vec::new(),
                note: TextEdit::default(),
                bundle: None,
            });
            s.error = None;
            tx.scroll_into_view("send-forward");
        })
        .disabled(s.channels.iter().all(|channel| channel.archived))
}

fn append_forward_form(item: El, s: &State, id: i64, in_timeline: bool) -> El {
    let Some(form) = s
        .forward
        .as_ref()
        .filter(|form| form.bundle.is_none() && form.id == id && form.in_timeline == in_timeline)
    else {
        return item;
    };
    item.child(forward_form(s, form))
}

fn forward_form(s: &State, form: &ForwardMessage) -> El {
    let in_timeline = form.in_timeline;
    let field = ComposerField::Forward(form.id, in_timeline);
    let mut editor = col()
        .gap(6.0)
        .padding(8.0)
        .border(1.0, line())
        .radius(6.0)
        .child(desktop_forward_bundles::destination_choices(s, form))
        .child(formatting_tools(
            "forward-note",
            "forward-note".into(),
            field,
            &form.note,
        ))
        .child(
            text_input(&form.note, s.message_composer_font())
                .key("forward-note")
                .label("Forwarding note")
                .placeholder("Add a note (optional)", muted())
                .min_h(36.0)
                .max_h(120.0)
                .px(8.0)
                .color(ink())
                .border(1.0, line())
                .radius(6.0)
                .on_edit(|s: &mut State| &mut s.forward.as_mut().unwrap().note)
                .on_input_key(move |s: &mut State, event, tx| {
                    if !in_timeline
                        && s.thread
                            .is_some_and(|root| s.thread_search_key(root, event, tx))
                    {
                        return true;
                    }
                    if let Some(format) = Format::shortcut(event) {
                        s.apply_composer_format(field, format, "forward-note", tx);
                        return true;
                    }
                    match composer_enter(event, tx, s.send_with_modifier, false) {
                        Some(ComposerEnter::Newline) => {
                            s.forward.as_mut().unwrap().note.insert("\n")
                        }
                        Some(ComposerEnter::Send { .. }) => s.send_forward(tx),
                        Some(ComposerEnter::Ignore) => (),
                        None => return false,
                    }
                    true
                })
                .on_submit(|s: &mut State, tx| s.send_forward(tx)),
        );
    if let Some(link) = &s.composer_link
        && link.field == field
    {
        editor = editor.child(composer_link_form(link));
    }
    editor.child(
        row()
            .gap(8.0)
            .child(button("cancel-forward", "Cancel", move |s| {
                s.forward = None;
                if s.composer_link
                    .as_ref()
                    .is_some_and(|link| link.field == field)
                {
                    s.composer_link = None;
                }
                s.error = None;
            }))
            .child(
                button_face("send-forward", "Forward")
                    .disabled(form.targets.is_empty())
                    .on_press_tx(|s: &mut State, tx| s.send_forward(tx)),
            ),
    )
}

fn append_message_tasks(mut item: El, s: &State, id: i64, in_timeline: bool) -> El {
    let archived = s.channel_archived(s.active);
    for task in s
        .tasks
        .iter()
        .filter(|task| task.source_message_id == Some(id))
    {
        let task_id = task.id;
        let done = task.status == "done";
        item = item.child(
            row()
                .key(format!("linked-task-{in_timeline}-{task_id}"))
                .items_center()
                .gap(6.0)
                .border(1.0, line())
                .radius(6.0)
                .padding(4.0)
                .child(
                    button_face(
                        format!("open-linked-task-{in_timeline}-{task_id}"),
                        &task.title,
                    )
                    .grow(1.0)
                    .min_w(0.0)
                    .on_press_tx(move |s: &mut State, tx| s.open_linked_task(task_id, tx)),
                )
                .child(
                    button(
                        format!("complete-linked-task-{in_timeline}-{task_id}"),
                        if done { "Reopen" } else { "Mark done" },
                        move |s| s.set_task_done(task_id, !done),
                    )
                    .disabled(archived),
                ),
        );
    }
    if in_timeline
        && !archived
        && let Some((_, title)) = s
            .task_from_message
            .as_ref()
            .filter(|(source, _)| *source == id)
    {
        item = item.child(
            col()
                .gap(8.0)
                .padding(8.0)
                .border(1.0, line())
                .radius(6.0)
                .child(
                    text_input(title, type_::BODY)
                        .key("task-from-message-title")
                        .label("Task title")
                        .placeholder("Task title", muted())
                        .h(36.0)
                        .px(8.0)
                        .color(ink())
                        .border(1.0, line())
                        .radius(6.0)
                        .on_edit(|s: &mut State| &mut s.task_from_message.as_mut().unwrap().1)
                        .on_submit(|s: &mut State, _| s.create_task_from_message()),
                )
                .child(
                    row()
                        .gap(8.0)
                        .child(button("cancel-task-from-message", "Cancel", |s| {
                            s.task_from_message = None;
                            s.error = None;
                        }))
                        .child(button(
                            "save-task-from-message",
                            "Create task",
                            State::create_task_from_message,
                        )),
                ),
        );
    }
    item
}

fn message(s: &State, m: &Message, in_timeline: bool) -> El {
    let id = m.id;
    let key = format!("post-{in_timeline}-{id}");
    if m.deleted {
        let item = col().key(key).child(label("Message deleted", muted()));
        return if in_timeline {
            item.child(button(format!("thread-{id}"), "Open thread", move |s| {
                s.open_thread(id)
            }))
        } else {
            item
        };
    }
    let mut heading = row()
        .gap(10.0)
        .items_center()
        .child(
            label(m.author.display_name.clone(), ink())
                .font(s.message_body_font())
                .key(format!("message-author-{in_timeline}-{id}-{}", m.author.id))
                .min_w(0.0)
                .truncate(),
        )
        .child(
            text(m.time.clone())
                .font(s.message_metadata_font())
                .color(muted()),
        );
    if m.edited {
        heading = heading.child(
            text("Edited")
                .font(s.message_metadata_font())
                .color(muted()),
        );
    }
    if s.agents.iter().any(|agent| agent.member.id == m.author.id) {
        heading = heading.child(text("Agent").font(s.message_metadata_font()).color(muted()));
    }
    let reference = references::workspace_message_link(&s.workspace_identity, s.active, id);
    heading = heading.child(
        text("Copy link")
            .font(type_::LABEL)
            .color(muted())
            .key(format!("copy-message-reference-{in_timeline}-{id}"))
            .role("button")
            .label("Copy message reference")
            .focusable(true)
            .px(4.0)
            .radius(4.0)
            .hover_fill(line())
            .on_press_tx(move |_: &mut State, tx| tx.copy(&reference)),
    );
    let anchor = ReminderAnchor {
        channel: s.active,
        message: id,
    };
    let reminder_title: String = m
        .body
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(80)
        .collect();
    heading = heading.child(
        text("Remind")
            .font(type_::LABEL)
            .color(muted())
            .key(format!("remind-message-{in_timeline}-{id}"))
            .role("button")
            .label("Set a reminder for this message")
            .focusable(true)
            .px(4.0)
            .radius(4.0)
            .hover_fill(line())
            .on_press_tx(move |s: &mut State, tx| {
                s.open_reminder_form(Some(anchor), reminder_title.clone(), tx)
            }),
    );
    let channel = s.active;
    let parent = s.thread.filter(|root| !in_timeline && *root != id);
    heading = heading.child(
        text("Unread from here")
            .font(type_::LABEL)
            .color(muted())
            .key(format!("mark-message-unread-{in_timeline}-{id}"))
            .role("button")
            .label("Mark unread from this message")
            .focusable(true)
            .px(4.0)
            .radius(4.0)
            .hover_fill(line())
            .on_press(move |s: &mut State| s.mark_unread_from(channel, parent, Some(id))),
    );
    let mut item = col().key(key).gap(5.0);
    if let Some(toggle) = desktop_forward_bundles::message_toggle(s, m, in_timeline) {
        item = item.child(row().child(toggle));
    }
    let mut item = item.child(heading);
    if let Some(source) = &m.forwarded_from {
        let title = format!("Forwarded from {}", source.channel_name);
        if source.available {
            let (channel, source_id, parent) =
                (source.channel_id, source.message_id, source.parent_id);
            item = item.child(row().child(
                button_face(format!("forward-source-{in_timeline}-{id}"), &title).on_press_tx(
                    move |s: &mut State, tx| s.reveal_message(channel, source_id, parent, tx),
                ),
            ));
        } else {
            item = item.child(label(format!("{title} · original deleted"), muted()));
        }
    }
    let saved = m.saved;
    let bookmark = button(
        format!("bookmark-{in_timeline}-{id}"),
        if saved { "Unsave" } else { "Save message" },
        move |s| s.set_message_saved(id, !saved),
    );
    let archived = s.channel_archived(s.active);
    if archived || m.author.id != s.local_member.id {
        let mut actions = row().gap(8.0).flex_wrap().child(bookmark);
        if let Some(quote) = desktop_quotes::quote_button(s, m, in_timeline) {
            actions = actions.child(quote);
        }
        if archived && m.forwarded_bundle.is_none() {
            actions = actions.child(forward_button(s, id, in_timeline));
        }
        if in_timeline && (!archived || m.replies > 0) {
            let title = if m.replies > 0 {
                "Open thread"
            } else {
                "Reply in thread"
            };
            actions = actions.child(button(format!("thread-{id}"), title, move |s| {
                s.open_thread(id)
            }));
        }
        let mut item =
            append_message_tasks(message_body(s, item, m, in_timeline), s, id, in_timeline)
                .child(actions);
        if !archived || !m.reactions.is_empty() {
            item = item.child(message_reactions(s, m, in_timeline, archived));
        }
        return append_forward_form(item, s, id, in_timeline);
    }
    if s.pending_delete == Some((id, in_timeline)) {
        return item
            .child(label(m.body.clone(), ink()))
            .child(label("Delete this message?", ink()))
            .child(
                row()
                    .gap(8.0)
                    .child(button("cancel-message-delete", "Cancel", |s| {
                        s.pending_delete = None;
                        s.error = None;
                    }))
                    .child(button(
                        "confirm-message-delete",
                        "Delete",
                        State::confirm_message_delete,
                    )),
            );
    }
    let input_key = format!("edit-body-{in_timeline}-{id}");
    if let Some(edit) = s
        .message_edit
        .as_ref()
        .filter(|edit| edit.id == id && edit.in_timeline == in_timeline)
    {
        let reference_editor = ComposerField::Edit(id);
        item = item.child(
            text_input(&edit.draft, s.message_composer_font())
                .key(input_key.clone())
                .label("Edit message")
                .color(ink())
                .border(1.0, line())
                .min_h(36.0)
                .padding(8.0)
                .radius(6.0)
                .on_edit(|s: &mut State| &mut s.message_edit.as_mut().unwrap().draft)
                .on_input_change(|s: &mut State, _| s.reference_navigation = None)
                .on_input_key({
                    let input_key = input_key.clone();
                    move |s: &mut State, event, tx| {
                        if !in_timeline
                            && s.thread
                                .is_some_and(|root| s.thread_search_key(root, event, tx))
                        {
                            return true;
                        }
                        if s.reference_key(reference_editor, event) {
                            return true;
                        }
                        let Some(format) = Format::shortcut(event) else {
                            return false;
                        };
                        s.apply_composer_format(reference_editor, format, &input_key, tx);
                        true
                    }
                })
                .on_submit(|s: &mut State, _| s.save_message_edit()),
        );
        if let Some(menu) = reference_menu(s, reference_editor) {
            item = item.child(menu);
        }
        item = item
            .child(formatting_toolbar(
                &input_key,
                input_key.clone(),
                edit.preview,
                reference_editor,
                &edit.draft,
                |s| {
                    let edit = s.message_edit.as_mut().unwrap();
                    edit.preview = !edit.preview;
                },
            ))
            .child(
                row()
                    .gap(8.0)
                    .child(
                        button("save-message-edit", "Save", State::save_message_edit)
                            .disabled(edit.conflict.is_some()),
                    )
                    .child(button("cancel-message-edit", "Cancel", |s| {
                        s.message_edit = None
                    })),
            );
        if let Some(link) = &s.composer_link
            && link.field == reference_editor
        {
            item = item.child(composer_link_form(link));
        }
        if edit.preview
            && let Ok(draft) = rich_composer::markdown(&edit.draft)
            && !draft.trim().is_empty()
        {
            item = item.child(composer_preview(s, "preview-body-edit", &draft));
        }
        if let Some(error) = &edit.error {
            item = item.child(label(error.clone(), ink()));
        }
        if let Some(current) = &edit.conflict {
            item = item.child(
                col()
                    .gap(6.0)
                    .padding(8.0)
                    .border(1.0, line())
                    .radius(6.0)
                    .child(label("This message changed while you were editing it. Review the saved version below.", ink()))
                    .child(composer_preview(s, "message-edit-conflict", current))
                    .child(button_face("continue-message-edit", "Keep editing my draft").on_press_tx({
                        let input_key = input_key.clone();
                        move |s: &mut State, tx| {
                            if let Some(edit) = &mut s.message_edit
                                && let Some(current) = edit.conflict.take()
                            {
                                edit.original = current;
                                tx.focus_when_shown(input_key.clone(), false);
                            }
                        }
                    })),
            );
        }
        return item;
    }

    let original = m.body.clone();
    let mut actions = row()
        .gap(8.0)
        .flex_wrap()
        .child(
            button_face(format!("edit-{in_timeline}-{id}"), "Edit")
                .label("Edit message")
                .disabled(m.forwarded_bundle.is_some())
                .on_press_tx(move |s: &mut State, tx| {
                    let mut draft = TextEdit::default();
                    draft.replace_text(&original);
                    s.message_edit = Some(MessageEdit {
                        id,
                        in_timeline,
                        original: original.clone(),
                        draft,
                        preview: false,
                        conflict: None,
                        error: None,
                    });
                    tx.focus_when_shown(input_key.clone(), true);
                }),
        )
        .child(
            button_face(format!("delete-{in_timeline}-{id}"), "Delete")
                .label("Delete message")
                .on_press_tx(move |s: &mut State, tx| {
                    s.pending_delete = Some((id, in_timeline));
                    tx.focus_when_shown("cancel-message-delete", true);
                }),
        )
        .child(bookmark);
    if let Some(quote) = desktop_quotes::quote_button(s, m, in_timeline) {
        actions = actions.child(quote);
    }
    item = append_message_tasks(message_body(s, item, m, in_timeline), s, id, in_timeline);
    if in_timeline {
        let title = match m.replies {
            0 => "Reply in thread".into(),
            1 => "1 reply".into(),
            n => format!("{n} replies"),
        };
        actions = actions.child(button(format!("thread-{id}"), &title, move |s| {
            s.open_thread(id)
        }));
    }
    append_forward_form(
        item.child(actions)
            .child(message_reactions(s, m, in_timeline, false)),
        s,
        id,
        in_timeline,
    )
}

fn sidebar_channel(s: &State, channel: &Channel) -> El {
    let id = channel.id;
    let count: i64 = s
        .unread
        .iter()
        .filter(|entry| entry.channel_id == id)
        .map(|entry| entry.count)
        .chain(
            s.followed_tasks
                .iter()
                .filter(|task| task.channel_id == id)
                .map(|task| task.unread),
        )
        .sum();
    let mut label = channel.label();
    if count > 0 {
        label.push_str(&format!(" ({count} unread)"));
    } else if s
        .unread
        .iter()
        .any(|entry| entry.channel_id == id && entry.manually_unread)
    {
        label.push_str(" · Unread");
    }
    if s.muted_channels.contains(&id) {
        label.push_str(" · Muted");
    }
    let item = button(format!("channel-{id}"), &label, move |s| s.select(id));
    if id == s.active
        && s.draft_list.is_none()
        && s.workspace_tasks.is_none()
        && s.saved_list.is_none()
        && s.artifacts_page.is_none()
        && !s.showing_inbox
        && s.profile_edit.is_none()
        && s.members_page.is_none()
        && s.computer_page.is_none()
    {
        item.fill(selected_color())
    } else {
        item
    }
}

fn sidebar(s: &State) -> El {
    if s.sidebar_collapsed {
        return desktop_shortcuts::collapsed_sidebar(s);
    }
    let mut list = col()
        .gap(4.0)
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default());
    let has_pinned = s
        .channels
        .iter()
        .any(|channel| channel.pinned && !channel.archived);
    for section in ["Pinned", "Channels", "Direct messages", "Archived"] {
        if section == "Archived" {
            for custom in &s.sidebar_sections {
                list = list.child(
                    text(custom.name.clone())
                        .key(format!("sidebar-section-{}", custom.id))
                        .font(type_::LABEL)
                        .color(muted()),
                );
                for channel in s.channels.iter().filter(|channel| {
                    !channel.archived
                        && !channel.pinned
                        && channel.sidebar_section == Some(custom.id)
                }) {
                    list = list.child(sidebar_channel(s, channel));
                }
            }
        }
        let mut channels = s
            .channels
            .iter()
            .filter(|channel| match section {
                "Pinned" => channel.pinned && !channel.archived,
                "Channels" => {
                    !channel.pinned
                        && !channel.archived
                        && channel.sidebar_section.is_none()
                        && channel.direct_handle.is_none()
                }
                "Direct messages" => {
                    !channel.pinned
                        && !channel.archived
                        && channel.sidebar_section.is_none()
                        && channel.direct_handle.is_some()
                }
                _ => channel.archived,
            })
            .peekable();
        if channels.peek().is_some()
            && (section != "Channels" || has_pinned || !s.sidebar_sections.is_empty())
        {
            list = list.child(
                text(section)
                    .key(format!("channel-section-{section}"))
                    .font(type_::LABEL)
                    .color(muted()),
            );
        }
        for channel in channels {
            list = list.child(sidebar_channel(s, channel));
        }
    }
    let drafts = button("show-drafts", "Drafts", State::show_drafts);
    let total_unread = s.inbox_unread_count();
    let inbox_title = if total_unread > 0 {
        format!("Inbox ({total_unread})")
    } else {
        "Inbox".into()
    };
    let drafts = if s.draft_list.is_some() {
        drafts.fill(selected_color())
    } else {
        drafts
    };
    let mut bar = col()
        .w(220.0)
        .h_full()
        .fill(sidebar_color())
        .padding(16.0)
        .gap(8.0)
        .child(
            row()
                .gap(8.0)
                .items_center()
                .child(desktop_workspaces::switcher(s))
                .child(
                    button_face("show-profile", "Profile")
                        .shortcut_hint(desktop_shortcuts::profile_hint())
                        .on_press_tx(State::open_profile),
                ),
        )
        .child(desktop_navigation::controls(s, false))
        .child(
            button("show-inbox", &inbox_title, State::show_inbox).fill(if s.showing_inbox {
                selected_color()
            } else {
                Color::TRANSPARENT
            }),
        )
        .child(
            button("show-saved", "Saved", State::show_saved).fill(if s.saved_list.is_some() {
                selected_color()
            } else {
                Color::TRANSPARENT
            }),
        )
        .child(
            button("show-artifacts", "Artifacts", State::show_artifacts).fill(
                if s.artifacts_page.is_some() {
                    selected_color()
                } else {
                    Color::TRANSPARENT
                },
            ),
        )
        .child(
            button_face("show-workspace-search", "Search")
                .shortcut_hint(desktop_shortcuts::search_hint())
                .fill(
                    if s.search
                        .as_ref()
                        .is_some_and(|search| search.channel.is_none())
                    {
                        selected_color()
                    } else {
                        Color::TRANSPARENT
                    },
                )
                .on_press_tx(|s: &mut State, tx| s.open_search(true, tx)),
        )
        .child(
            button("show-workspace-tasks", "Tasks", State::show_workspace_tasks).fill(
                if s.workspace_tasks.is_some() {
                    selected_color()
                } else {
                    Color::TRANSPARENT
                },
            ),
        )
        .child(button("show-members", "Members", State::show_members).fill(
            if s.members_page.is_some() {
                selected_color()
            } else {
                Color::TRANSPARENT
            },
        ))
        .child(
            button("show-computers", "Computers", State::show_computers).fill(
                if s.computer_page.is_some() {
                    selected_color()
                } else {
                    Color::TRANSPARENT
                },
            ),
        )
        .child(drafts)
        .child(button("new-channel", "New channel", |s| {
            s.creating_channel = !s.creating_channel
        }));
    if s.creating_channel {
        bar = bar
            .child(
                text_input(&s.channel_name, type_::BODY)
                    .key("channel-name")
                    .label("Channel name")
                    .placeholder("Channel name", muted())
                    .h(34.0)
                    .px(8.0)
                    .color(ink())
                    .fill(paper())
                    .border(1.0, line())
                    .radius(6.0)
                    .on_edit(|s: &mut State| &mut s.channel_name)
                    .on_submit(|s: &mut State, _| s.create_channel()),
            )
            .child(
                row()
                    .gap(4.0)
                    .child(button("create-channel", "Create", State::create_channel))
                    .child(
                        button("new-channel-private", "Private", |s| {
                            s.creating_private_channel = !s.creating_private_channel;
                        })
                        .role("checkbox")
                        .checked(s.creating_private_channel)
                        .fill(if s.creating_private_channel {
                            selected_color()
                        } else {
                            Color::TRANSPARENT
                        }),
                    ),
            );
    }
    bar = bar.child(list);
    if let Some(draft) = &s.new_section {
        bar = bar
            .child(
                text_input(draft, type_::BODY)
                    .key("sidebar-section-name")
                    .label("Section name")
                    .placeholder("Section name", muted())
                    .single_line()
                    .h(34.0)
                    .px(8.0)
                    .fill(paper())
                    .color(ink())
                    .border(1.0, line())
                    .radius(6.0)
                    .on_edit(|s: &mut State| s.new_section.as_mut().unwrap())
                    .on_submit(|s: &mut State, _| s.create_sidebar_section()),
            )
            .child(
                row()
                    .gap(4.0)
                    .child(button(
                        "save-sidebar-section",
                        "Create section",
                        State::create_sidebar_section,
                    ))
                    .child(button("cancel-sidebar-section", "Cancel", |s| {
                        s.new_section = None;
                        s.error = None;
                    })),
            );
    } else {
        bar = bar.child(desktop_shortcuts::sidebar_actions(
            button_face("new-sidebar-section", "New section").on_press_tx(|s: &mut State, tx| {
                s.new_section = Some(TextEdit::default());
                tx.focus_when_shown("sidebar-section-name", true);
            }),
        ));
    }
    bar
}

fn load_task_search_hits(
    db: &Workspace,
    panel: &TaskStatusPanel,
) -> rusqlite::Result<Option<Vec<TaskComment>>> {
    panel
        .comment_search
        .as_ref()
        .and_then(|search| search.submitted.as_deref())
        .map(|query| db.search_task_comments(panel.channel, panel.id, query))
        .transpose()
}

fn task_comment_search(s: &State, search: &TaskCommentSearch) -> El {
    let mut form = col()
        .gap(6.0)
        .child(
            text_input(&search.query, type_::BODY)
                .key("task-comment-search-query")
                .label("Search in task")
                .placeholder("Find a phrase", muted())
                .single_line()
                .min_h(34.0)
                .px(8.0)
                .color(ink())
                .border(1.0, line())
                .radius(6.0)
                .on_edit(|s: &mut State| {
                    &mut s
                        .task_status_panel
                        .as_mut()
                        .unwrap()
                        .comment_search
                        .as_mut()
                        .unwrap()
                        .query
                })
                .on_submit(|s: &mut State, _| s.run_task_comment_search()),
        )
        .child(
            row()
                .gap(8.0)
                .child(button(
                    "submit-task-comment-search",
                    "Search",
                    State::run_task_comment_search,
                ))
                .child(button("close-task-comment-search", "Close search", |s| {
                    if let Some(panel) = &mut s.task_status_panel {
                        panel.comment_search = None;
                    }
                })),
        );
    if search.submitted.is_some() && search.hits.is_empty() {
        form = form.child(label("No matching comments.", muted()));
    }
    if !search.hits.is_empty() {
        let mut results = col().gap(2.0).max_h(128.0).scroll(ScrollSpec::default());
        for comment in &search.hits {
            let id = comment.id;
            let snippet: String = comment
                .body
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(100)
                .collect();
            let title = format!("{} · {snippet}", comment.author);
            results = results.child(
                button_face_with_font(
                    format!("task-search-result-{id}"),
                    &title,
                    s.message_body_font(),
                )
                .on_press_tx(move |_: &mut State, tx| {
                    tx.scroll_into_view(format!("task-comment-{id}"))
                }),
            );
        }
        form = form.child(results);
    }
    form
}

fn task_comment_change_form(s: &State, change: &TaskCommentChange, available: bool) -> El {
    let input_key = "edit-task-comment-body";
    let field = ComposerField::TaskCommentEdit(change.id);
    let mut form = col().gap(4.0);
    let confirm_label = if let Some(draft) = &change.draft {
        form = form
            .child(formatting_tools(
                "edit-task-comment",
                input_key.into(),
                field,
                draft,
            ))
            .child(
                text_input(draft, s.message_composer_font())
                    .key(input_key)
                    .label("Edit task comment")
                    .min_h(36.0)
                    .max_h(120.0)
                    .padding(8.0)
                    .color(ink())
                    .border(1.0, line())
                    .radius(6.0)
                    .on_edit(move |s: &mut State| s.composer_field_mut(field).unwrap())
                    .on_input_key(move |s: &mut State, event, tx| {
                        let Some(format) = Format::shortcut(event) else {
                            return false;
                        };
                        s.apply_composer_format(field, format, input_key, tx);
                        true
                    }),
            );
        if let Some(link) = &s.composer_link
            && link.field == field
        {
            form = form.child(composer_link_form(link));
        }
        "Save comment"
    } else {
        form = form.child(label("Delete this comment and its attachments?", ink()));
        "Delete comment"
    };
    if let Some(error) = &change.error {
        form = form.child(label(error.clone(), ink()));
    } else if !available {
        form = form.child(label("This comment can no longer be changed.", muted()));
    }
    form.child(
        row()
            .gap(8.0)
            .child(
                button(
                    "confirm-task-comment-change",
                    confirm_label,
                    State::save_task_comment_change,
                )
                .disabled(!available),
            )
            .child(button(
                "cancel-task-comment-change",
                "Cancel",
                State::cancel_task_comment_change,
            )),
    )
}

fn task_discussion(s: &State, panel: &TaskStatusPanel, archived: bool) -> El {
    let task = panel.id;
    let channel = panel.channel;
    let target = DraftTarget::Task(task);
    let mut discussion = col().gap(8.0).pt(8.0).child(
        row()
            .gap(8.0)
            .items_center()
            .child(text("Discussion").font(type_::TITLE).color(ink()).grow(1.0))
            .child(
                button_face("search-in-task", "Search in task")
                    .on_press_tx(State::open_task_comment_search),
            ),
    );
    if let Some(search) = &panel.comment_search {
        discussion = discussion.child(task_comment_search(s, search));
    }
    if panel.comments.is_empty() {
        discussion = discussion.child(label("No comments yet.", muted()));
    }
    for comment in &panel.comments {
        let mut card = col()
            .key(format!("task-comment-{}", comment.id))
            .gap(4.0)
            .padding(8.0)
            .border(1.0, line())
            .radius(6.0)
            .child(label(comment.author.clone(), ink()).font(s.message_body_font()))
            .child(
                text(if comment.edited {
                    format!("{} · Edited", comment.time)
                } else {
                    comment.time.clone()
                })
                .font(s.message_metadata_font())
                .color(muted()),
            );
        let filename_caption = comment
            .attachments
            .iter()
            .map(|file| file.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        if comment.attachments.is_empty() || comment.body != filename_caption {
            card = card.child(markdown_body(s, channel, &comment.body).key("comment-body"));
        }
        for attachment in &comment.attachments {
            card = card.child(attachment_actions(
                s,
                format!("export-task-attachment-{}", attachment.id),
                attachment,
                !archived,
            ));
        }
        if !archived && comment.author_id == s.local_member.id {
            let id = comment.id;
            if let Some(change) = &panel.comment_change {
                if change.id == id {
                    card = card.child(task_comment_change_form(s, change, true));
                }
            } else {
                card = card.child(
                    row()
                        .gap(8.0)
                        .child(
                            button_face(format!("edit-task-comment-{id}"), "Edit").on_press_tx(
                                move |s: &mut State, tx| s.open_task_comment_change(id, true, tx),
                            ),
                        )
                        .child(
                            button_face(format!("delete-task-comment-{id}"), "Delete").on_press_tx(
                                move |s: &mut State, tx| s.open_task_comment_change(id, false, tx),
                            ),
                        ),
                );
            }
        }
        discussion = discussion.child(card);
    }
    if let Some(change) = &panel.comment_change
        && (archived || !panel.comments.iter().any(|comment| comment.id == change.id))
    {
        discussion = discussion.child(task_comment_change_form(s, change, false));
    }
    if !archived && let Some(draft) = s.task_comment_drafts.get(&task) {
        let field = ComposerField::TaskComment(channel, task);
        let mut composer = col()
            .gap(4.0)
            .key("task-comment-composer")
            .on_drop_files(move |s: &mut State, paths, _| s.attach_files(channel, target, paths))
            .child(formatting_tools(
                "task-comment",
                "task-comment-draft".into(),
                field,
                draft,
            ))
            .child(
                text_input(draft, s.message_composer_font())
                    .key("task-comment-draft")
                    .label("Task comment")
                    .placeholder("Write a comment", muted())
                    .min_h(36.0)
                    .max_h(120.0)
                    .padding(8.0)
                    .color(ink())
                    .border(1.0, line())
                    .radius(6.0)
                    .on_edit(move |s: &mut State| s.task_comment_drafts.entry(task).or_default())
                    .on_input_change(move |s: &mut State, _| {
                        s.persist_task_comment_draft(channel, task)
                    })
                    .on_input_key(move |s: &mut State, event, tx| {
                        if let Some(format) = Format::shortcut(event) {
                            s.apply_composer_format(field, format, "task-comment-draft", tx);
                            return true;
                        }
                        match composer_enter(event, tx, s.send_with_modifier, false) {
                            Some(ComposerEnter::Newline) => {
                                s.task_comment_drafts.entry(task).or_default().insert("\n");
                                s.persist_task_comment_draft(channel, task);
                            }
                            Some(ComposerEnter::Send { .. }) => s.post_task_comment(tx),
                            Some(ComposerEnter::Ignore) => (),
                            None => return false,
                        }
                        true
                    })
                    .on_submit(|s: &mut State, tx| s.post_task_comment(tx)),
            );
        if let Some(link) = &s.composer_link
            && link.field == field
        {
            composer = composer.child(composer_link_form(link));
        }
        composer = composer.child(
            row()
                .gap(8.0)
                .child(
                    button_face("post-task-comment", "Post comment")
                        .on_press_tx(|s: &mut State, tx| s.post_task_comment(tx)),
                )
                .child(button("attach-task-comment", "Attach", move |s| {
                    if let Some(paths) = pick_attachment_files() {
                        s.attach_files(channel, target, &paths);
                    }
                })),
        );
        if let Some(files) = s.pending_files.get(&(channel, target)) {
            for file in files {
                composer = composer.child(draft_attachment_row(
                    format!("remove-task-comment-attachment-{}", file.id),
                    channel,
                    target,
                    file,
                ));
            }
        }
        discussion = discussion.child(composer);
    }
    discussion
}

fn task_status_controls(s: &State, task: &Task, panel: &TaskStatusPanel, archived: bool) -> El {
    let mut controls = col().padding(8.0).gap(6.0).border(1.0, line()).radius(6.0);
    if let Some(channel) = s
        .channels
        .iter()
        .find(|channel| channel.id == panel.channel)
    {
        let reference = if channel.direct_handle.is_some() {
            format!("task #{}", task.id)
        } else {
            format!("{}:#{}", channel.reference(), task.id)
        };
        let followed = s
            .followed_tasks
            .iter()
            .any(|follow| follow.task_id == task.id);
        let channel = panel.channel;
        let id = task.id;
        let link = references::workspace_task_link(&s.workspace_identity, channel, id);
        controls = controls.child(
            row()
                .gap(8.0)
                .items_center()
                .child(
                    button_face(format!("copy-task-reference-{id}"), &reference)
                        .label(format!("Copy task reference {reference}"))
                        .on_press_tx(move |_: &mut State, tx| tx.copy(&link)),
                )
                .child(button(
                    format!("toggle-task-follow-{id}"),
                    if followed {
                        "Unfollow task"
                    } else {
                        "Follow task"
                    },
                    move |s| s.set_task_followed(channel, id, !followed),
                )),
        );
    }
    if let Some(edit) = panel.edit.as_ref().filter(|_| !archived) {
        controls = controls
            .child(label("Title", ink()))
            .child(
                text_input(&edit.title, type_::BODY)
                    .key("edit-task-title")
                    .label("Task title")
                    .single_line()
                    .h(36.0)
                    .px(8.0)
                    .color(ink())
                    .border(1.0, line())
                    .radius(6.0)
                    .on_edit(|s: &mut State| {
                        &mut s
                            .task_status_panel
                            .as_mut()
                            .unwrap()
                            .edit
                            .as_mut()
                            .unwrap()
                            .title
                    })
                    .on_submit(|s: &mut State, _| s.save_task_details()),
            )
            .child(label("Description", ink()))
            .child(
                text_input(&edit.description, type_::BODY)
                    .key("edit-task-description")
                    .label("Task description")
                    .min_h(64.0)
                    .max_h(192.0)
                    .padding(8.0)
                    .color(ink())
                    .border(1.0, line())
                    .radius(6.0)
                    .on_edit(|s: &mut State| {
                        &mut s
                            .task_status_panel
                            .as_mut()
                            .unwrap()
                            .edit
                            .as_mut()
                            .unwrap()
                            .description
                    })
                    .on_submit(|s: &mut State, _| {
                        if let Some(edit) = s
                            .task_status_panel
                            .as_mut()
                            .and_then(|panel| panel.edit.as_mut())
                        {
                            edit.description.insert("\n");
                        }
                    }),
            )
            .child(
                row()
                    .gap(8.0)
                    .child(button(
                        "save-task-details",
                        "Save",
                        State::save_task_details,
                    ))
                    .child(button("cancel-task-details", "Cancel", |s| {
                        if let Some(panel) = &mut s.task_status_panel {
                            panel.edit = None;
                        }
                    })),
            );
        if let Some(error) = &edit.error {
            controls = controls.child(label(error.clone(), ink()));
        }
        return controls;
    }
    if !task.description.is_empty() {
        controls = controls.child(label(task.description.clone(), ink()));
    }
    if let Some(reason) = &panel.backlog_reason {
        return controls
            .child(
                text_input(reason, type_::BODY)
                    .key("task-backlog-reason")
                    .label("Backlog reason")
                    .placeholder("Reason (optional)", muted())
                    .h(34.0)
                    .px(8.0)
                    .color(ink())
                    .border(1.0, line())
                    .radius(6.0)
                    .on_edit(|s: &mut State| {
                        s.task_status_panel
                            .as_mut()
                            .unwrap()
                            .backlog_reason
                            .as_mut()
                            .unwrap()
                    })
                    .on_submit(|s: &mut State, _| s.confirm_task_backlog()),
            )
            .child(
                row()
                    .gap(8.0)
                    .child(button("cancel-backlog", "Cancel", |s| {
                        if let Some(panel) = &mut s.task_status_panel {
                            panel.backlog_reason = None;
                        }
                    }))
                    .child(button(
                        "confirm-backlog",
                        "Move to Backlog",
                        State::confirm_task_backlog,
                    )),
            );
    }
    let id = task.id;
    let channel = task.channel_id;
    for group in TASK_STATUSES.chunks(3).filter(|_| !archived) {
        let mut options = row().gap(4.0);
        for &(status, title) in group {
            let option = button_face(format!("task-move-{status}"), title).on_press_tx(
                move |s: &mut State, tx| s.choose_task_status(channel, id, status, tx),
            );
            options = options.child(if status == task.status {
                option.fill(selected_color())
            } else {
                option
            });
        }
        controls = controls.child(options);
    }
    if !panel.history.is_empty() {
        controls = controls.child(text("Status history").font(type_::LABEL).color(muted()));
    }
    for change in &panel.history {
        let status = task_status_label(&change.status);
        let detail = match &change.reason {
            Some(reason) => format!("{status} · {reason}"),
            None => status.to_owned(),
        };
        controls = controls.child(
            col()
                .gap(3.0)
                .child(label(detail, ink()))
                .child(text(change.time.clone()).font(type_::LABEL).color(muted())),
        );
    }
    let assignee = task.assignee.as_ref();
    controls = controls.child(label(
        assignee.map_or_else(
            || "Unassigned".into(),
            |member| format!("Assigned to {}", member.display_name),
        ),
        muted(),
    ));
    if let Some(reason) = &task.assignment_reason {
        controls =
            controls.child(label(format!("Handoff · {reason}"), ink()).key("task-handoff-note"));
    }
    let assigned_to_me = assignee.is_some_and(|member| member.id == s.local_member.id);
    if !archived && (assigned_to_me || assignee.is_none()) {
        controls = controls.child(button(
            "toggle-task-assignment",
            if assigned_to_me {
                "Unassign me"
            } else {
                "Assign to me"
            },
            move |s| s.assign_task_to_me(channel, id, !assigned_to_me),
        ));
    }
    if !archived && !s.agents.is_empty() {
        let expected_assignee = assignee.map(|member| member.id);
        let expected_revision = task.revision;
        controls = controls.child(
            button(
                "choose-task-assignee",
                if panel.assignee_edit.is_some() {
                    "Cancel assignment"
                } else {
                    "Change assignee"
                },
                move |s| {
                    if let Some(panel) = &mut s.task_status_panel {
                        panel.assignee_edit =
                            panel.assignee_edit.is_none().then(|| TaskAssigneeEdit {
                                expected_assignee,
                                expected_revision,
                                reason: TextEdit::default(),
                                error: None,
                            });
                    }
                },
            )
            .expanded(panel.assignee_edit.is_some()),
        );
        if let Some(edit) = &panel.assignee_edit {
            controls = controls.child(
                text_input(&edit.reason, type_::BODY)
                    .key("task-assignment-reason")
                    .label("Handoff note")
                    .placeholder("Handoff note (optional)", muted())
                    .single_line()
                    .h(36.0)
                    .px(8.0)
                    .color(ink())
                    .border(1.0, line())
                    .radius(6.0)
                    .on_edit(|s: &mut State| {
                        &mut s
                            .task_status_panel
                            .as_mut()
                            .unwrap()
                            .assignee_edit
                            .as_mut()
                            .unwrap()
                            .reason
                    }),
            );
            if let Some(error) = &edit.error {
                controls = controls.child(label(error.clone(), ink()).key("task-assignment-error"));
            }
            let direct_peer = s
                .channels
                .iter()
                .find(|place| place.id == channel)
                .and_then(|place| place.direct_handle.as_deref());
            let members = std::iter::once((None, "Unassigned"))
                .chain(std::iter::once((
                    Some(s.local_member.id),
                    s.local_member.display_name.as_str(),
                )))
                .chain(
                    s.agents
                        .iter()
                        .filter(|agent| direct_peer.is_none_or(|peer| agent.handle == peer))
                        .map(|agent| (Some(agent.member.id), agent.member.display_name.as_str())),
                );
            for (member, name) in members {
                let option = button(
                    format!("assign-task-member-{}", member.unwrap_or(0)),
                    name,
                    move |s| s.select_task_assignee(member),
                );
                controls = controls.child(if expected_assignee == member {
                    option.fill(selected_color())
                } else {
                    option
                });
            }
        }
    }
    if !archived {
        let title = task.title.clone();
        let description = task.description.clone();
        controls = controls.child(button_face("edit-task-details", "Edit task").on_press_tx(
            move |s: &mut State, tx| {
                if let Some(panel) = &mut s.task_status_panel {
                    panel.edit = Some(TaskEdit {
                        original_title: title.clone(),
                        original_description: description.clone(),
                        title: TextEdit::new(title.clone()),
                        description: TextEdit::new(description.clone()),
                        error: None,
                    });
                    tx.scroll_into_view("edit-task-title");
                    tx.focus_when_shown("edit-task-title", true);
                }
            },
        ));
    }
    controls = controls.child(
        button(
            "toggle-task-revision-history",
            if panel.revisions.is_some() {
                "Hide revision history"
            } else {
                "Revision history"
            },
            State::toggle_task_revision_history,
        )
        .expanded(panel.revisions.is_some()),
    );
    if let Some(revisions) = &panel.revisions {
        for revision in revisions {
            controls = controls.child(task_revision_card(revision));
        }
    }
    if !archived {
        let revision = task.revision;
        if panel.delete_revision.is_some() {
            controls = controls
                .child(label(
                    format!("Delete task #{} and its discussion?", task.id),
                    ink(),
                ))
                .child(
                    row()
                        .gap(4.0)
                        .child(button("cancel-task-delete", "Cancel", |s| {
                            if let Some(panel) = &mut s.task_status_panel {
                                panel.delete_revision = None;
                            }
                        }))
                        .child(button(
                            "confirm-task-delete",
                            "Delete task",
                            State::confirm_task_delete,
                        )),
                );
        } else {
            controls = controls.child(button_face("delete-task", "Delete task").on_press_tx(
                move |s: &mut State, tx| {
                    if let Some(panel) = &mut s.task_status_panel {
                        panel.delete_revision = Some(revision);
                        s.error = None;
                        tx.focus_when_shown("cancel-task-delete", true);
                    }
                },
            ));
        }
    }
    controls.child(task_discussion(s, panel, archived))
}

fn task_revision_card(revision: &TaskRevision) -> El {
    let status = task_status_label(&revision.status);
    let mut card = col()
        .key(format!("task-revision-{}", revision.revision))
        .gap(4.0)
        .padding(8.0)
        .border(1.0, line())
        .radius(6.0)
        .child(label(
            format!("Revision {} · {status}", revision.revision),
            ink(),
        ))
        .child(
            text(revision.time.clone())
                .font(type_::LABEL)
                .color(muted()),
        )
        .child(label(revision.title.clone(), ink()));
    if !revision.description.is_empty() {
        card = card.child(label(revision.description.clone(), ink()));
    }
    if let Some(assignee) = &revision.assignee {
        card = card.child(label(format!("Assigned to {assignee}"), muted()));
    }
    if let Some(reason) = &revision.assignment_reason {
        card = card.child(label(reason.clone(), ink()));
    }
    card
}

fn tasks_panel(s: &State) -> El {
    let mut list = col()
        .key(format!("tasks-{}", s.active))
        .grow(1.0)
        .min_h(0.0)
        .gap(12.0)
        .padding(16.0)
        .scroll(ScrollSpec::default());
    if s.tasks.is_empty() {
        list = list.child(label("No tasks yet.", muted()));
    }
    for task in &s.tasks {
        let id = task.id;
        let done = task.status == "done";
        list = list.child(
            col()
                .key(format!("channel-task-{id}"))
                .gap(4.0)
                .child(label(task.title.clone(), ink()).min_w(0.0))
                .child(
                    row()
                        .gap(8.0)
                        .items_center()
                        .child(
                            button(
                                format!("task-status-menu-{id}"),
                                task_status_label(&task.status),
                                move |s| {
                                    if s.task_status_panel
                                        .as_ref()
                                        .is_some_and(|panel| panel.id == id)
                                    {
                                        s.task_status_panel = None;
                                    } else {
                                        s.load_task_history(s.active, id);
                                    }
                                },
                            )
                            .fill(desktop_theme::task_status_colors(&task.status).0),
                        )
                        .child(
                            button(
                                format!("task-status-{id}"),
                                if done { "Reopen" } else { "Mark done" },
                                move |s| s.set_task_done(id, !done),
                            )
                            .disabled(s.channel_archived(s.active)),
                        ),
                ),
        );
        if let Some(panel) = s.task_status_panel.as_ref().filter(|panel| panel.id == id) {
            list = list.child(task_status_controls(
                s,
                task,
                panel,
                s.channel_archived(s.active),
            ));
        }
    }
    col()
        .w(320.0)
        .h_full()
        .border_sides([0.0, 0.0, 0.0, 1.0], line())
        .child(
            row()
                .h(60.0)
                .px(16.0)
                .gap(12.0)
                .items_center()
                .child(text("Tasks").font(type_::TITLE).color(ink()).grow(1.0))
                .child(button("close-tasks", "Close", |s| s.showing_tasks = false)),
        )
        .child(list)
        .child(
            row()
                .padding(16.0)
                .gap(8.0)
                .items_center()
                .child(
                    text_input(&s.task_title, type_::BODY)
                        .key("task-title")
                        .label("Task title")
                        .placeholder("Task title", muted())
                        .grow(1.0)
                        .min_w(0.0)
                        .h(34.0)
                        .px(8.0)
                        .color(ink())
                        .border(1.0, line())
                        .radius(6.0)
                        .on_edit(|s: &mut State| &mut s.task_title)
                        .on_submit(|s: &mut State, _| s.create_task()),
                )
                .child(button("create-task", "Add task", State::create_task)),
        )
}

fn search_page(s: &State, search: &ChannelSearch, channel: &Channel) -> El {
    let active = channel.id;
    let mut results = col()
        .grow(1.0)
        .min_h(0.0)
        .gap(6.0)
        .scroll(ScrollSpec::default());
    if let Some(hits) = &search.hits {
        if hits.is_empty() {
            results = results.child(label("No matching messages.", muted()));
        }
        for hit in hits {
            let id = hit.id;
            let channel_id = hit.channel_id;
            let parent = hit.parent_id;
            let body = hit.body.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut title = if parent.is_some() {
                format!("Thread reply · {body}")
            } else {
                body
            };
            if search.channel.is_none()
                && let Some(place) = s.channels.iter().find(|channel| channel.id == channel_id)
            {
                title = format!("{} · {title}", place.label());
            }
            let thread_starter = search.thread == Some(id);
            results = results.child(
                button_face_with_font(format!("search-hit-{id}"), &title, s.message_body_font())
                    .on_press_tx(move |s: &mut State, tx| {
                        if thread_starter && s.thread == Some(id) {
                            s.search = None;
                            s.error = None;
                            s.scroll_history_to(Some(id), id, tx);
                        } else {
                            s.reveal_message(channel_id, id, parent, tx);
                        }
                    }),
            );
        }
    }
    if search.has_more {
        results = results.child(button(
            "show-more-search-results",
            "Show more results",
            State::show_more_search_results,
        ));
    }
    let sender = search.sender.and_then(|id| {
        std::iter::once(&s.local_member)
            .chain(s.agents.iter().map(|agent| &agent.member))
            .find(|member| member.id == id)
    });
    let sender_label = sender.map_or_else(
        || "Any sender".into(),
        |member| format!("From {}", member.display_name),
    );
    let selected_channel = search
        .channel
        .filter(|id| *id != active)
        .and_then(|id| s.channels.iter().find(|place| place.id == id));
    let channel_label = selected_channel.map_or_else(
        || "Choose channel".into(),
        |place| format!("In {}", place.label()),
    );
    let mut page = col()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .padding(24.0)
        .gap(16.0)
        .child(
            row()
                .gap(8.0)
                .items_center()
                .child(button("close-search", "Back", State::close_search))
                .child(
                    text_input(&search.query, type_::BODY)
                        .key("search-query")
                        .label("Search messages")
                        .placeholder("Search messages or paste a Raft link", muted())
                        .grow(1.0)
                        .min_w(0.0)
                        .h(34.0)
                        .px(8.0)
                        .color(ink())
                        .border(1.0, line())
                        .radius(6.0)
                        .on_edit(|s: &mut State| &mut s.search.as_mut().unwrap().query)
                        .on_input_key(State::search_escape_key)
                        .on_submit(|s: &mut State, _| s.run_search()),
                )
                .child(button("submit-search", "Search", State::run_search))
                .child(
                    button_face("open-copied-raft-link", "Open link")
                        .disabled(search.query.text.trim().is_empty())
                        .on_press_tx(State::open_copied_link),
                ),
        )
        .child(
            row()
                .gap(8.0)
                .children(search.thread.map(|_| {
                    text("In this thread")
                        .font(type_::LABEL)
                        .color(ink())
                        .fill(selected_color())
                        .padding(8.0)
                        .radius(6.0)
                }))
                .child(
                    button(
                        "search-scope-channel",
                        &format!("In {}", channel.label()),
                        move |s| s.set_search_scope(Some(active)),
                    )
                    .fill(
                        if search.channel == Some(active) && search.thread.is_none() {
                            selected_color()
                        } else {
                            Color::TRANSPARENT
                        },
                    ),
                )
                .child(
                    button("search-scope-workspace", "All channels", |s| {
                        s.set_search_scope(None)
                    })
                    .fill(if search.channel.is_none() {
                        selected_color()
                    } else {
                        Color::TRANSPARENT
                    }),
                )
                .child(
                    button("pick-search-channel", &channel_label, |s| {
                        s.toggle_search_picker(SearchPicker::Channel)
                    })
                    .expanded(search.picker == Some(SearchPicker::Channel)),
                )
                .child(
                    button("pick-search-sender", &sender_label, |s| {
                        s.toggle_search_picker(SearchPicker::Sender)
                    })
                    .expanded(search.picker == Some(SearchPicker::Sender)),
                )
                .child(
                    button("pick-search-dates", "Date range", |s| {
                        s.toggle_search_picker(SearchPicker::Dates)
                    })
                    .expanded(search.picker == Some(SearchPicker::Dates))
                    .fill(if search.dates.is_empty() {
                        Color::TRANSPARENT
                    } else {
                        selected_color()
                    }),
                )
                .scroll_x(),
        )
        .child(
            row()
                .gap(8.0)
                .child(
                    button("search-sort-relevant", "Relevant", |s| {
                        s.set_search_sort(SearchSort::Relevant)
                    })
                    .fill(if search.sort == SearchSort::Relevant {
                        selected_color()
                    } else {
                        Color::TRANSPARENT
                    }),
                )
                .child(
                    button("search-sort-recent", "Recent", |s| {
                        s.set_search_sort(SearchSort::Recent)
                    })
                    .fill(if search.sort == SearchSort::Recent {
                        selected_color()
                    } else {
                        Color::TRANSPARENT
                    }),
                ),
        );
    if let Some(picker) = search.picker {
        page = page.child(match picker {
            SearchPicker::Dates => search_date_options(search),
            _ => search_options(s, picker),
        });
    }
    if let Some(error) = &s.error {
        page = page.child(label(error.clone(), desktop_theme::danger_strong()));
    }
    row()
        .w_full()
        .h_full()
        .fill(paper())
        .child(sidebar(s))
        .child(page.child(results))
}

fn search_options(s: &State, picker: SearchPicker) -> El {
    let mut choices = col()
        .gap(2.0)
        .max_h(144.0)
        .scroll(ScrollSpec::default())
        .padding(4.0)
        .border(1.0, line())
        .radius(6.0);
    match picker {
        SearchPicker::Channel => {
            for place in &s.channels {
                let id = place.id;
                choices = choices.child(button(
                    format!("search-channel-{id}"),
                    &place.label(),
                    move |s| {
                        s.set_search_scope(Some(id));
                    },
                ));
            }
        }
        SearchPicker::Sender => {
            choices = choices.child(button("search-sender-any", "Any sender", |s| {
                s.set_search_sender(None)
            }));
            let members =
                std::iter::once(&s.local_member).chain(s.agents.iter().map(|agent| &agent.member));
            for member in members {
                let id = member.id;
                choices = choices.child(button(
                    format!("search-sender-{id}"),
                    &member.display_name,
                    move |s| s.set_search_sender(Some(id)),
                ));
            }
        }
        SearchPicker::Dates => unreachable!(),
    }
    choices
}

fn search_date_options(search: &ChannelSearch) -> El {
    let field = |key: &str, title: &str, value: &TextEdit| {
        text_input(value, type_::BODY)
            .key(key)
            .label(title)
            .placeholder("YYYY-MM-DD", muted())
            .single_line()
            .h(34.0)
            .min_w(0.0)
            .px(8.0)
            .color(ink())
            .border(1.0, line())
            .radius(6.0)
            .on_submit(|s: &mut State, _| s.apply_search_dates())
    };
    col()
        .gap(8.0)
        .padding(8.0)
        .border(1.0, line())
        .radius(6.0)
        .child(
            row()
                .gap(8.0)
                .child(
                    col()
                        .gap(4.0)
                        .grow(1.0)
                        .min_w(0.0)
                        .child(label("After (UTC, inclusive)", ink()))
                        .child(
                            field("search-date-after", "After (UTC, inclusive)", &search.after)
                                .on_edit(|s: &mut State| &mut s.search.as_mut().unwrap().after),
                        ),
                )
                .child(
                    col()
                        .gap(4.0)
                        .grow(1.0)
                        .min_w(0.0)
                        .child(label("Before (UTC, exclusive)", ink()))
                        .child(
                            field(
                                "search-date-before",
                                "Before (UTC, exclusive)",
                                &search.before,
                            )
                            .on_edit(|s: &mut State| &mut s.search.as_mut().unwrap().before),
                        ),
                ),
        )
        .child(
            row()
                .gap(8.0)
                .child(button(
                    "apply-search-dates",
                    "Apply dates",
                    State::apply_search_dates,
                ))
                .child(button(
                    "clear-search-dates",
                    "Clear dates",
                    State::clear_search_dates,
                )),
        )
}

fn inbox_page(s: &State) -> El {
    let mut list = col()
        .key("inbox-scroll")
        .grow(1.0)
        .min_h(0.0)
        .gap(8.0)
        .scroll(ScrollSpec::default());
    match s.inbox_view {
        InboxView::Mentions
            if s.inbox_mentions.is_empty()
                && !s
                    .artifact_notices
                    .iter()
                    .any(|notice| notice.reason == "mentioned") =>
        {
            list = list.child(label("No mentions yet.", muted()));
        }
        InboxView::Threads if s.followed_threads.is_empty() => {
            list = list.child(label("No followed threads.", muted()))
        }
        InboxView::Tasks if s.followed_tasks.is_empty() => {
            list = list.child(label("No followed tasks.", muted()))
        }
        InboxView::Unread
            if !s.unread.iter().any(UnreadConversation::in_inbox)
                && s.followed_tasks.iter().all(|task| task.unread == 0)
                && s.reminders
                    .iter()
                    .all(|reminder| reminder.pending_at.is_none())
                && s.artifact_notices.is_empty() =>
        {
            list = list.child(label("No unread messages.", muted()));
        }
        _ => (),
    }
    if s.inbox_view == InboxView::Mentions {
        for mention in s.inbox_mentions.iter().take(s.mention_limit as usize) {
            let channel = mention.channel_id;
            let target = mention.target;
            let Some(place) = s.channels.iter().find(|place| place.id == channel) else {
                continue;
            };
            let (key, location) = match target {
                MentionTarget::Message { id, parent } => (
                    format!("inbox-message-mention-{id}"),
                    parent.map_or_else(
                        || place.label(),
                        |root| format!("Thread {root} in {}", place.label()),
                    ),
                ),
                MentionTarget::TaskComment { id, task } => (
                    format!("inbox-task-mention-{id}"),
                    format!("Task #{task} in {}", place.label()),
                ),
            };
            let excerpt: String = mention
                .body
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(160)
                .collect();
            let author = if mention.unread {
                format!("{} · Unread", mention.author)
            } else {
                mention.author.clone()
            };
            let heading = format!("{location} · {author}");
            list = list.child(
                col()
                    .key(key)
                    .role("button")
                    .label(format!("{heading} · {excerpt}"))
                    .focusable(true)
                    .padding(8.0)
                    .gap(4.0)
                    .border(1.0, line())
                    .radius(6.0)
                    .hover_fill(sidebar_color())
                    .child(
                        label(heading, muted())
                            .font(s.message_metadata_font())
                            .truncate(),
                    )
                    .child(label(excerpt, ink()).font(s.message_body_font()).truncate())
                    .on_press_tx(move |s: &mut State, tx| {
                        s.open_conversation_source(channel, target, tx)
                    }),
            );
        }
        if s.inbox_mentions.len() > s.mention_limit as usize {
            list = list.child(button(
                "more-inbox-mentions",
                "Show more mentions",
                State::show_more_inbox_mentions,
            ));
        }
    }
    if s.inbox_view == InboxView::Reminders && s.reminder_draft.is_none() {
        list =
            list.child(
                row()
                    .gap(8.0)
                    .flex_wrap()
                    .child(button_face("new-reminder", "New reminder").on_press_tx(
                        |s: &mut State, tx| s.open_reminder_form(None, String::new(), tx),
                    ))
                    .child(
                        button_face("toggle-finished-reminders", "Show finished")
                            .role("checkbox")
                            .checked(s.show_finished_reminders)
                            .fill(if s.show_finished_reminders {
                                selected_color()
                            } else {
                                Color::TRANSPARENT
                            })
                            .on_press(State::toggle_finished_reminders),
                    ),
            );
        if s.reminders.is_empty() {
            list = list.child(label(
                if s.show_finished_reminders {
                    "No reminders."
                } else {
                    "No active reminders."
                },
                muted(),
            ));
        }
    }
    if s.inbox_view == InboxView::Reminders
        && let Some(draft) = &s.reminder_draft
    {
        list = list.child(reminder_form(draft));
    }
    for notice in s.artifact_notices.iter().filter(|notice| {
        s.inbox_view == InboxView::Unread
            || (s.inbox_view == InboxView::Mentions && notice.reason == "mentioned")
    }) {
        list = list.child(desktop_artifacts::notice_card(notice));
    }
    for reminder in s.reminders.iter().filter(|entry| {
        s.inbox_view == InboxView::Reminders
            || (s.inbox_view == InboxView::Unread && entry.pending_at.is_some())
    }) {
        let show_history = s.inbox_view == InboxView::Reminders;
        let history = s
            .reminder_history
            .as_ref()
            .filter(|(id, _)| show_history && *id == reminder.id)
            .map(|(_, events)| events.as_slice());
        list = list.child(reminder_card(reminder, show_history, history));
    }
    for entry in s
        .followed_threads
        .iter()
        .filter(|_| s.inbox_view == InboxView::Threads)
    {
        let channel = entry.channel_id;
        let root = entry.root_id;
        let Some(place) = s.channels.iter().find(|place| place.id == channel) else {
            continue;
        };
        let preview: String = entry
            .body
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(90)
            .collect();
        let title = format!("{} · {preview}", place.label());
        list = list.child(
            button_face_with_font(
                format!("followed-thread-{channel}-{root}"),
                &title,
                s.message_body_font(),
            )
            .on_press(move |s: &mut State| s.open_conversation(channel, Some(root))),
        );
    }
    for entry in s
        .unread
        .iter()
        .filter(|entry| s.inbox_view == InboxView::Unread && entry.in_inbox())
    {
        let channel = entry.channel_id;
        let root = entry.parent_id;
        let Some(place) = s.channels.iter().find(|place| place.id == channel) else {
            continue;
        };
        let location = root.map_or_else(
            || place.label(),
            |id| format!("Thread {id} in {}", place.label()),
        );
        let mut title = location;
        if entry.activity_count != 0 {
            title.push_str(&format!(" ({})", entry.activity_count));
        }
        if entry.has_muted_mention {
            title.push_str(" · Mention");
        } else if entry.manually_unread && entry.activity_count == 0 {
            title.push_str(" · Unread");
        }
        let Some(through) = entry.activity_through else {
            continue;
        };
        let first = entry.first_activity;
        let key = format!("unread-{channel}-{}", root.unwrap_or_default());
        list = list.child(
            row()
                .gap(8.0)
                .items_center()
                .child(
                    button_face(key.clone(), &title)
                        .on_press_tx(move |s: &mut State, tx| {
                            if let Some(first) = first {
                                s.reveal_message(channel, first, root, tx);
                            } else {
                                s.open_conversation(channel, root);
                            }
                        })
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(
                    button(format!("{key}-done"), "Done", move |s| {
                        s.finish_inbox_conversation(channel, root, through)
                    })
                    .label(format!("Mark {title} done")),
                ),
        );
    }
    for entry in s.followed_tasks.iter().filter(|task| {
        s.inbox_view == InboxView::Tasks || (s.inbox_view == InboxView::Unread && task.unread > 0)
    }) {
        let channel = entry.channel_id;
        let task = entry.task_id;
        let Some(place) = s.channels.iter().find(|place| place.id == channel) else {
            continue;
        };
        let mut title = format!("{} · {}", place.label(), entry.title);
        if entry.unread > 0 {
            title.push_str(&format!(" ({} unread)", entry.unread));
        }
        let open = button_face(format!("inbox-task-{task}"), &title)
            .on_press_tx(move |s: &mut State, tx| s.open_task_in_channel(channel, task, tx));
        if s.inbox_view == InboxView::Unread
            && let Some(through) = entry.activity_through
        {
            list = list.child(
                row()
                    .gap(8.0)
                    .items_center()
                    .child(open.grow(1.0).min_w(0.0))
                    .child(
                        button(format!("inbox-task-{task}-done"), "Done", move |s| {
                            s.finish_inbox_task(task, through);
                        })
                        .label(format!("Mark {title} done")),
                    ),
            );
        } else {
            list = list.child(open);
        }
    }
    let mut tabs = row().gap(8.0).scroll_x();
    for (key, label, view) in [
        ("inbox-unread", "Unread", InboxView::Unread),
        ("inbox-mentions", "Mentions", InboxView::Mentions),
        ("inbox-followed", "Followed threads", InboxView::Threads),
        ("inbox-tasks", "Followed tasks", InboxView::Tasks),
        ("inbox-reminders", "Reminders", InboxView::Reminders),
    ] {
        tabs = tabs.child(button(key, label, move |s| s.select_inbox_view(view)).fill(
            if s.inbox_view == view {
                selected_color()
            } else {
                Color::TRANSPARENT
            },
        ));
    }
    let mut page = col()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .padding(24.0)
        .gap(16.0)
        .child(text("Inbox").font(type_::TITLE).color(ink()))
        .child(tabs);
    if let Some(error) = &s.error {
        page = page.child(label(error.clone(), desktop_theme::danger_strong()));
    }
    row()
        .w_full()
        .h_full()
        .fill(paper())
        .child(sidebar(s))
        .child(page.child(list))
}

fn reminder_form(draft: &ReminderDraft) -> El {
    let field = |key: &str, title: &str, value: &TextEdit| {
        text_input(value, type_::BODY)
            .key(key)
            .label(title)
            .single_line()
            .h(34.0)
            .px(8.0)
            .color(ink())
            .border(1.0, line())
            .radius(6.0)
            .on_submit(|s: &mut State, _| s.save_reminder())
    };
    let editing = draft.original.is_some();
    let delay_field = || {
        let caption = if editing {
            "Reschedule in minutes (optional)"
        } else {
            "In minutes"
        };
        col().grow(1.0).gap(4.0).child(label(caption, ink())).child(
            field("reminder-minutes", caption, &draft.minutes)
                .on_edit(|s: &mut State| &mut s.reminder_draft.as_mut().unwrap().minutes),
        )
    };
    col()
        .key("reminder-form")
        .h_fit()
        .gap(8.0)
        .padding(8.0)
        .border(1.0, line())
        .radius(6.0)
        .child(
            row()
                .gap(8.0)
                .items_center()
                .child(label("Reminder title", ink()))
                .child(
                    button_face("reminder-calendar", "Daily or weekly")
                        .role("checkbox")
                        .checked(draft.calendar)
                        .fill(if draft.calendar {
                            selected_color()
                        } else {
                            Color::TRANSPARENT
                        })
                        .on_press(|s: &mut State| {
                            let draft = s.reminder_draft.as_mut().unwrap();
                            draft.calendar = !draft.calendar;
                            s.error = None;
                        }),
                ),
        )
        .child(
            field("reminder-title", "Reminder title", &draft.title)
                .on_edit(|s: &mut State| &mut s.reminder_draft.as_mut().unwrap().title),
        )
        .child(if draft.calendar {
            let fields = col()
                .gap(4.0)
                .child(label("Repeat rule", ink()))
                .child(
                    field(
                        "reminder-calendar-rule",
                        "Repeat rule",
                        &draft.calendar_rule,
                    )
                    .placeholder("daily@09:00 or weekly:mon,fri@09:00", muted())
                    .on_edit(|s: &mut State| &mut s.reminder_draft.as_mut().unwrap().calendar_rule),
                )
                .child(label("Time zone", ink()))
                .child(
                    field("reminder-calendar-zone", "Time zone", &draft.calendar_zone).on_edit(
                        |s: &mut State| &mut s.reminder_draft.as_mut().unwrap().calendar_zone,
                    ),
                );
            if editing {
                fields.child(delay_field())
            } else {
                fields
            }
        } else {
            row().gap(8.0).child(delay_field()).child(
                col()
                    .grow(1.0)
                    .gap(4.0)
                    .child(label("Repeat every (minutes or seconds, optional)", ink()))
                    .child(
                        field("reminder-repeat", "Repeat interval", &draft.repeat_minutes).on_edit(
                            |s: &mut State| &mut s.reminder_draft.as_mut().unwrap().repeat_minutes,
                        ),
                    ),
            )
        })
        .child(
            row()
                .gap(8.0)
                .child(button(
                    if editing {
                        "save-reminder-edit"
                    } else {
                        "schedule-reminder"
                    },
                    if editing { "Save changes" } else { "Schedule" },
                    State::save_reminder,
                ))
                .child(button("cancel-reminder-draft", "Cancel", |s| {
                    s.reminder_draft = None;
                    s.error = None;
                })),
        )
}

fn reminder_card(reminder: &Reminder, show_history: bool, history: Option<&[ReminderEvent]>) -> El {
    let id = reminder.id;
    let revision = reminder.revision;
    let fired = reminder.pending_at.is_some();
    let active = matches!(reminder.status.as_str(), "scheduled" | "fired");
    let mut actions = row().gap(8.0).flex_wrap();
    if let Some(anchor) = reminder.anchor {
        actions = actions.child(
            button_face(format!("reminder-source-{id}"), "Open message")
                .on_press_tx(move |s: &mut State, tx| s.reveal_reminder_source(anchor, tx)),
        );
    }
    if reminder.status == "scheduled" {
        actions = actions.child(
            button_face(format!("edit-reminder-{id}"), "Edit")
                .on_press_tx(move |s: &mut State, tx| s.edit_reminder(id, tx)),
        );
    }
    if active {
        let pending_revision = reminder.pending_revision;
        actions = actions.child(button(
            format!("snooze-reminder-{id}"),
            "Snooze 10 min",
            move |s| match reminders::due_after(600, reminders::now()) {
                Ok(due) => s.change_reminder(id, revision, ReminderChange::Snooze(due)),
                Err(error) => s.error = Some(error.into()),
            },
        ));
        let action = if fired { "Dismiss" } else { "Cancel" };
        actions = actions.child(button(format!("finish-reminder-{id}"), action, move |s| {
            s.change_reminder(
                id,
                pending_revision.unwrap_or(revision),
                if fired {
                    ReminderChange::Acknowledge
                } else {
                    ReminderChange::Cancel
                },
            );
        }));
        if fired && reminder.status == "scheduled" {
            actions = actions.child(button(
                format!("cancel-recurring-reminder-{id}"),
                if reminder.repeat.is_some() {
                    "Stop repeats"
                } else {
                    "Cancel upcoming"
                },
                move |s| {
                    s.change_reminder(id, revision, ReminderChange::Cancel);
                },
            ));
        }
    }
    if show_history {
        actions = actions.child(button(
            format!("toggle-reminder-history-{id}"),
            if history.is_some() {
                "Hide history"
            } else {
                "History"
            },
            move |s| s.toggle_reminder_history(id),
        ));
    }
    let timing = match reminder.status.as_str() {
        "acknowledged" => "Dismissed".into(),
        "canceled" => "Canceled".into(),
        _ => reminder
            .pending_label()
            .map_or_else(|| reminder.due_label(), |time| format!("Due · {time}")),
    };
    let mut card = col()
        .key(format!("reminder-{id}"))
        .gap(4.0)
        .padding(8.0)
        .border(1.0, line())
        .radius(6.0)
        .child(label(reminder.title.clone(), ink()))
        .child(label(timing, muted()));
    if let Some(details) = &reminder.trigger_details {
        card = card.child(label(details.clone(), ink()).key(format!("reminder-details-{id}")));
    }
    if active && let Some(repeat) = &reminder.repeat {
        let cadence = repeat.label();
        let detail = if fired {
            format!("Repeats {cadence} · Next {}", reminder.due_label())
        } else {
            format!("Repeats {cadence}")
        };
        card = card.child(label(detail, muted()));
    }
    card = card.child(actions);
    if let Some(events) = history {
        let mut list = col().key(format!("reminder-history-{id}")).gap(4.0);
        for event in events.iter().rev() {
            let action = match event.kind.as_str() {
                "snapshot" => "State at upgrade",
                "scheduled" => "Scheduled",
                "updated" => "Edited",
                "fired" => "Fired",
                "snoozed" => "Snoozed",
                "acknowledged" => "Dismissed",
                "canceled" => "Canceled",
                other => other,
            };
            let time = event.time_label();
            let next = event
                .next_label()
                .map_or_else(String::new, |next| format!(" · Next {next}"));
            list = list.child(label(format!("{time} · {action}{next}"), muted()));
        }
        card = card.child(list);
    }
    card
}

fn saved_page(s: &State, saved: &[MessagePreview]) -> El {
    let mut list = col()
        .grow(1.0)
        .min_h(0.0)
        .gap(8.0)
        .scroll(ScrollSpec::default());
    if saved.is_empty() {
        list = list.child(label("No saved messages.", muted()));
    }
    for message in saved {
        let id = message.id;
        let channel = message.channel_id;
        let parent = message.parent_id;
        let Some(place) = s.channels.iter().find(|place| place.id == channel) else {
            continue;
        };
        let location = if parent.is_some() {
            format!("Thread in {}", place.label())
        } else {
            place.label()
        };
        let preview = message
            .body
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        list = list.child(
            row()
                .gap(8.0)
                .items_center()
                .padding(8.0)
                .border(1.0, line())
                .radius(6.0)
                .child(
                    col()
                        .key(format!("saved-message-{id}"))
                        .grow(1.0)
                        .min_w(0.0)
                        .role("button")
                        .focusable(true)
                        .label(format!("{location}: {preview}"))
                        .padding(6.0)
                        .gap(4.0)
                        .hover_fill(sidebar_color())
                        .child(text(location).font(type_::LABEL).color(muted()).truncate())
                        .child(label(preview, ink()).font(s.message_body_font()).truncate())
                        .on_press_tx(move |s: &mut State, tx| {
                            s.reveal_message(channel, id, parent, tx)
                        }),
                )
                .child(button(format!("remove-saved-{id}"), "Unsave", move |s| {
                    s.set_message_saved(id, false)
                })),
        );
    }
    let mut page = col()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .padding(24.0)
        .gap(16.0)
        .child(text("Saved").font(type_::TITLE).color(ink()));
    if let Some(error) = &s.error {
        page = page.child(label(error.clone(), desktop_theme::danger_strong()));
    }
    row()
        .w_full()
        .h_full()
        .fill(paper())
        .child(sidebar(s))
        .child(page.child(list))
}

fn drafts_page(s: &State, drafts: &[Draft]) -> El {
    let mut list = col()
        .grow(1.0)
        .min_h(0.0)
        .gap(8.0)
        .scroll(ScrollSpec::default());
    if drafts.is_empty() {
        list = list.child(label("No unsent messages.", muted()));
    }
    for draft in drafts {
        let channel = draft.channel_id;
        let target = draft.target();
        let Some(place) = s.channels.iter().find(|place| place.id == channel) else {
            continue;
        };
        let (key, location) = match target {
            DraftTarget::Conversation(parent) => (
                format!("draft-{channel}-{}", parent.unwrap_or(0)),
                if parent.is_some() {
                    format!("Thread in {}", place.label())
                } else {
                    place.label()
                },
            ),
            DraftTarget::Task(task) => (
                format!("draft-task-{task}"),
                format!("Task #{task} in {}", place.label()),
            ),
        };
        let preview = if draft.body.trim().is_empty() {
            draft
                .files
                .iter()
                .map(|file| file.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            draft.body.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        let body = draft.body.clone();
        list = list.child(
            col()
                .key(key)
                .role("button")
                .label(format!("{location}: {preview}"))
                .focusable(true)
                .padding(12.0)
                .gap(4.0)
                .min_w(0.0)
                .radius(6.0)
                .border(1.0, line())
                .hover_fill(sidebar_color())
                .child(text(location).font(type_::LABEL).color(muted()).truncate())
                .child(label(preview, ink()).font(s.message_body_font()).truncate())
                .on_press_tx(move |s: &mut State, tx| match target {
                    DraftTarget::Conversation(parent) => s.resume_draft(channel, parent, tx),
                    DraftTarget::Task(task) => {
                        s.resume_task_comment_draft(channel, task, &body, tx)
                    }
                }),
        );
    }
    let mut page = col()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .padding(24.0)
        .gap(16.0)
        .child(text("Drafts").font(type_::TITLE).color(ink()));
    if let Some(error) = &s.error {
        page = page.child(label(error.clone(), desktop_theme::danger_strong()));
    }
    row()
        .w_full()
        .h_full()
        .fill(paper())
        .child(sidebar(s))
        .child(page.child(list))
}

fn workspace_task_card(s: &State, task: &Task, board: bool) -> El {
    let id = task.id;
    let channel = task.channel_id;
    let mut place = s
        .channels
        .iter()
        .find(|place| place.id == channel)
        .map(|place| place.label())
        .unwrap_or_default();
    if let Some(assignee) = &task.assignee {
        place = format!("{place} · {}", assignee.display_name);
    }
    let heading = if board { col() } else { row().items_center() };
    let mut entry = col()
        .key(format!("workspace-task-{id}"))
        .padding(12.0)
        .gap(8.0)
        .border(1.0, line())
        .radius(6.0)
        .child(
            heading
                .gap(8.0)
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(4.0)
                        .child(label(task.title.clone(), ink()))
                        .child(text(place).font(type_::LABEL).color(muted())),
                )
                .child(
                    button(
                        format!("workspace-task-status-{id}"),
                        task_status_label(&task.status),
                        move |s| {
                            if s.task_status_panel
                                .as_ref()
                                .is_some_and(|panel| panel.id == id)
                            {
                                s.task_status_panel = None;
                            } else {
                                s.load_task_history(channel, id);
                            }
                        },
                    )
                    .fill(desktop_theme::task_status_colors(&task.status).0),
                )
                .child(button(
                    format!("workspace-task-channel-{id}"),
                    "Open channel",
                    move |s| {
                        s.select(channel);
                        if s.error.is_none() {
                            s.thread = None;
                            s.channel_files = None;
                            s.showing_channel_details = false;
                            s.showing_tasks = true;
                            s.load_task_history(channel, id);
                        }
                    },
                )),
        );
    if let Some(source) = task.source_message_id {
        entry = entry.child(
            button_face(format!("workspace-task-source-{id}"), "View source message")
                .on_press_tx(move |s: &mut State, tx| s.show_task_source(channel, source, tx)),
        );
    }
    if let Some(panel) = s.task_status_panel.as_ref().filter(|panel| panel.id == id) {
        entry = entry.child(task_status_controls(
            s,
            task,
            panel,
            s.channel_archived(channel),
        ));
    }
    entry
}

#[derive(Default)]
struct TaskBoardBounds {
    viewport: Option<[f32; 4]>,
    columns: Vec<(&'static str, [f32; 4])>,
}

impl TaskBoardBounds {
    fn target(&self, point: [f32; 2]) -> Option<&'static str> {
        let contains = |[x, y, w, h]: [f32; 4]| {
            (x..x + w).contains(&point[0]) && (y..y + h).contains(&point[1])
        };
        if self.viewport.is_some_and(contains) {
            self.columns
                .iter()
                .find_map(|&(status, rect)| contains(rect).then_some(status))
        } else {
            None
        }
    }
}

fn task_board(s: &State, workspace: &WorkspaceTasks, tasks: &[&Task], cx: &mut Cx<State>) -> El {
    let mut board = row()
        .key("workspace-task-board")
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .gap(12.0)
        .scroll_x();
    let bounds = std::rc::Rc::new(TaskBoardBounds {
        viewport: cx.window_layout("workspace-task-board"),
        columns: TASK_STATUSES
            .iter()
            .filter(|(status, _)| workspace.status.is_none_or(|filter| filter == *status))
            .filter_map(|&(status, _)| {
                cx.window_layout(&format!("task-column-{status}"))
                    .map(|rect| (status, rect))
            })
            .collect(),
    });
    for (status, title) in TASK_STATUSES
        .into_iter()
        .chain(std::iter::once(("in_review", "In review")).filter(|_| {
            workspace
                .tasks
                .iter()
                .any(|task| task.status == "in_review")
        }))
        .filter(|(status, _)| workspace.status.is_none_or(|filter| filter == *status))
    {
        let collapsed = workspace.collapsed_columns.contains(status);
        let cards: Vec<_> = tasks
            .iter()
            .copied()
            .filter(|task| task.status == status)
            .collect();
        let count = cards.len();
        let heading = button(
            format!("task-column-toggle-{status}"),
            &format!("{title} ({count})"),
            move |s| {
                if let Some(list) = &mut s.workspace_tasks
                    && !list.collapsed_columns.remove(status)
                {
                    list.collapsed_columns.insert(status);
                }
            },
        )
        .expanded(!collapsed);
        let mut column = col()
            .key(format!("task-column-{status}"))
            .w(252.0)
            .h_full()
            .min_h(0.0)
            .padding(8.0)
            .gap(8.0)
            .radius(8.0)
            .fill(if workspace.drop_target == Some(status) {
                selected_color()
            } else {
                sidebar_color()
            })
            .child(heading);
        if !collapsed {
            let mut body = col()
                .grow(1.0)
                .min_h(0.0)
                .gap(8.0)
                .scroll(ScrollSpec::default());
            for task in cards {
                let id = task.id;
                let channel = task.channel_id;
                let original = task.status.clone();
                let bounds = bounds.clone();
                body = body.child(
                    workspace_task_card(s, task, true)
                        .fill(paper())
                        .drag_threshold(6.0)
                        .on_drag(move |s: &mut State, drag, tx| {
                            if s.channel_archived(channel) {
                                return;
                            }
                            let target = bounds
                                .target(drag.window_point())
                                .filter(|status| *status != original);
                            if let Some(list) = &mut s.workspace_tasks {
                                list.drop_target = if drag.phase == rune::Phase::Move {
                                    target
                                } else {
                                    None
                                };
                            }
                            if drag.phase == rune::Phase::Up
                                && !drag.cancelled()
                                && let Some(status) = target
                            {
                                s.choose_task_status(channel, id, status, tx);
                            }
                        }),
                );
            }
            column = column.child(body);
        }
        board = board.child(column);
    }
    board
}

fn new_task_form(s: &State, form: &NewTask) -> El {
    let mut channels = row().gap(4.0).scroll_x();
    for channel in s.channels.iter().filter(|channel| !channel.archived) {
        let id = channel.id;
        let choice = button(
            format!("new-task-channel-{id}"),
            &channel.label(),
            move |s| {
                if let Some(form) = s
                    .workspace_tasks
                    .as_mut()
                    .and_then(|list| list.new_task.as_mut())
                {
                    form.channel = id;
                }
            },
        );
        channels = channels.child(if id == form.channel {
            choice.fill(selected_color())
        } else {
            choice
        });
    }
    col()
        .key("workspace-new-task-form")
        .gap(8.0)
        .padding(12.0)
        .border(1.0, line())
        .radius(6.0)
        .child(text("Post in").font(type_::LABEL).color(muted()))
        .child(channels)
        .child(
            text_input(&form.title, type_::BODY)
                .key("workspace-new-task-title")
                .label("Task title")
                .placeholder("Task title", muted())
                .h(36.0)
                .px(8.0)
                .color(ink())
                .border(1.0, line())
                .radius(6.0)
                .on_edit(|s: &mut State| {
                    &mut s
                        .workspace_tasks
                        .as_mut()
                        .unwrap()
                        .new_task
                        .as_mut()
                        .unwrap()
                        .title
                })
                .on_submit(|s: &mut State, tx| s.create_workspace_task(tx)),
        )
        .child(
            row()
                .gap(8.0)
                .child(button("workspace-cancel-new-task", "Cancel", |s| {
                    if let Some(list) = &mut s.workspace_tasks {
                        list.new_task = None;
                    }
                    s.error = None;
                }))
                .child(
                    button_face("workspace-save-new-task", "Send and create task")
                        .on_press_tx(|s: &mut State, tx| s.create_workspace_task(tx)),
                ),
        )
}

fn workspace_tasks_page(s: &State, workspace: &WorkspaceTasks, cx: &mut Cx<State>) -> El {
    let query = workspace.query.text.trim().to_lowercase();
    let member_id = s.local_member.id;
    let assigned_to_me = |task: &Task| {
        task.assignee
            .as_ref()
            .is_some_and(|assignee| assignee.id == member_id)
    };
    let in_scope = |task: &Task| {
        !workspace.mine
            || (!matches!(task.status.as_str(), "done" | "closed")
                && (task.created_by == member_id || assigned_to_me(task)))
    };
    let tasks: Vec<_> = workspace
        .tasks
        .iter()
        .filter(|task| in_scope(task))
        .filter(|task| {
            workspace.status.is_none_or(|status| status == task.status)
                && (query.is_empty() || task.title.to_lowercase().contains(&query))
        })
        .collect();
    let count = tasks.len();
    let mut list = if s.show_task_board {
        task_board(s, workspace, &tasks, cx)
    } else {
        let mut list = col()
            .grow(1.0)
            .min_h(0.0)
            .gap(8.0)
            .scroll(ScrollSpec::default());
        if workspace.mine {
            for (assigned, title) in [(true, "Assigned to you"), (false, "Started by you")] {
                let mut group = tasks
                    .iter()
                    .copied()
                    .filter(|task| assigned_to_me(task) == assigned)
                    .peekable();
                if group.peek().is_some() {
                    list = list.child(text(title).key(title).font(type_::LABEL).color(muted()));
                    for task in group {
                        list = list.child(workspace_task_card(s, task, false));
                    }
                }
            }
        } else {
            for task in tasks {
                list = list.child(workspace_task_card(s, task, false));
            }
        }
        list
    };
    if count == 0 && !s.show_task_board {
        list = list.child(label(
            if workspace.tasks.is_empty() {
                "No tasks yet."
            } else {
                "No matching tasks."
            },
            muted(),
        ));
    }
    let mut filters = row().gap(4.0).scroll_x();
    for (status, title) in std::iter::once((None, "All statuses"))
        .chain(
            TASK_STATUSES
                .into_iter()
                .map(|(status, title)| (Some(status), title)),
        )
        .chain(
            std::iter::once((Some("in_review"), "In review")).filter(|_| {
                workspace
                    .tasks
                    .iter()
                    .any(|task| task.status == "in_review")
            }),
        )
    {
        let filter = button(
            format!("filter-tasks-{}", status.unwrap_or("all")),
            title,
            move |s| {
                if let Some(list) = &mut s.workspace_tasks {
                    list.status = status;
                }
                s.task_status_panel = None;
            },
        );
        filters = filters.child(if workspace.status == status {
            filter.fill(selected_color())
        } else {
            filter
        });
    }
    let total = workspace.tasks.iter().filter(|task| in_scope(task)).count();
    let count = if count == total {
        count.to_string()
    } else {
        format!("{count} / {total}")
    };
    let mut page = col()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .padding(24.0)
        .gap(12.0)
        .child(
            row()
                .gap(8.0)
                .items_center()
                .child(text("Tasks").font(type_::TITLE).color(ink()))
                .child(label(count, muted()))
                .child(
                    button("tasks-scope-mine", "Mine", |s| {
                        if let Some(list) = &mut s.workspace_tasks {
                            list.mine = true;
                        }
                        s.task_status_panel = None;
                    })
                    .fill(if workspace.mine {
                        selected_color()
                    } else {
                        Color::TRANSPARENT
                    }),
                )
                .child(
                    button("tasks-scope-all", "All", |s| {
                        if let Some(list) = &mut s.workspace_tasks {
                            list.mine = false;
                        }
                        s.task_status_panel = None;
                    })
                    .fill(if !workspace.mine {
                        selected_color()
                    } else {
                        Color::TRANSPARENT
                    }),
                )
                .child(rune::el().grow(1.0))
                .child(
                    button_face("workspace-new-task", "New task")
                        .disabled(s.channels.iter().all(|channel| channel.archived))
                        .on_press_tx(|s: &mut State, tx| {
                            let target = s
                                .channels
                                .iter()
                                .find(|channel| channel.id == s.active && !channel.archived)
                                .or_else(|| s.channels.iter().find(|channel| !channel.archived));
                            if let Some(list) = &mut s.workspace_tasks
                                && list.new_task.is_none()
                                && let Some(target) = target
                            {
                                list.new_task = Some(NewTask {
                                    channel: target.id,
                                    title: TextEdit::default(),
                                });
                                s.error = None;
                            }
                            tx.focus_when_shown("workspace-new-task-title", true);
                        }),
                )
                .child(
                    button("tasks-layout-list", "List", |s| s.show_task_board = false).fill(
                        if !s.show_task_board {
                            selected_color()
                        } else {
                            Color::TRANSPARENT
                        },
                    ),
                )
                .child(
                    button("tasks-layout-board", "Board", |s| s.show_task_board = true).fill(
                        if s.show_task_board {
                            selected_color()
                        } else {
                            Color::TRANSPARENT
                        },
                    ),
                ),
        )
        .child(
            text_input(&workspace.query, type_::BODY)
                .key("workspace-task-query")
                .label("Search tasks")
                .placeholder("Search tasks", muted())
                .h(36.0)
                .px(8.0)
                .color(ink())
                .border(1.0, line())
                .radius(6.0)
                .on_edit(|s: &mut State| &mut s.workspace_tasks.as_mut().unwrap().query),
        )
        .child(filters);
    if let Some(form) = &workspace.new_task {
        page = page.child(new_task_form(s, form));
    }
    if let Some(error) = &s.error {
        page = page.child(label(error.clone(), desktop_theme::danger_strong()));
    }
    row()
        .w_full()
        .h_full()
        .fill(paper())
        .child(sidebar(s))
        .child(page.child(list))
}

fn channel_files_panel(s: &State, files: &ChannelFiles) -> El {
    let pane = col()
        .w(320.0)
        .h_full()
        .min_h(0.0)
        .padding(16.0)
        .gap(12.0)
        .border_sides([0.0, 0.0, 0.0, 1.0], line())
        .child(
            row()
                .gap(8.0)
                .items_center()
                .child(text("Files").font(type_::TITLE).color(ink()).grow(1.0))
                .child(button(
                    "close-channel-files",
                    "Close",
                    State::toggle_channel_files,
                )),
        );
    if let Some((id, preview)) = &files.preview
        && let Some(file) = files.files.iter().find(|file| file.attachment.id == *id)
    {
        let name = file.attachment.name.clone();
        let id = *id;
        let channel = s.active;
        let source = file.source;
        let view_source = match source {
            MentionTarget::Message { .. } => "View message",
            MentionTarget::TaskComment { .. } => "View task comment",
        };
        let content =
            desktop_attachment_preview::content(s, preview, id, &name, "channel-file-image");
        let save_name = name.clone();
        let mut actions = row()
            .gap(4.0)
            .flex_wrap()
            .child(button(
                format!("save-channel-file-{id}"),
                "Save file",
                move |s| s.export_attachment(id, &save_name),
            ))
            .child(
                button_face(format!("show-channel-file-source-{id}"), view_source).on_press_tx(
                    move |s: &mut State, tx| s.open_conversation_source(channel, source, tx),
                ),
            );
        if let Some(action) = desktop_artifacts::attachment_action(
            s,
            format!("save-channel-file-artifact-{id}"),
            id,
            !s.channel_archived(channel),
        ) {
            actions = actions.child(action);
        }
        return pane
            .child(button("back-to-channel-files", "Back to files", |s| {
                if let Some(panel) = &mut s.channel_files {
                    panel.preview = None;
                }
            }))
            .child(label(name.clone(), ink()))
            .child(label(format!("{} · {}", file.author, file.time), muted()))
            .child(label(format!("{} bytes", file.bytes), muted()))
            .child(actions)
            .child(content);
    }
    let query = files.query.text.trim().to_lowercase();
    let mut list = col()
        .grow(1.0)
        .min_h(0.0)
        .gap(6.0)
        .scroll(ScrollSpec::default());
    let matching_artifacts: Vec<_> = files
        .artifacts
        .iter()
        .filter(|artifact| query.is_empty() || artifact.title.to_lowercase().contains(&query))
        .collect();
    if !matching_artifacts.is_empty() {
        list = list.child(label("Artifacts", muted()));
        for artifact in matching_artifacts.iter() {
            let id = artifact.id;
            list = list.child(button(
                format!("channel-files-artifact-{id}"),
                &artifact.title,
                move |s| {
                    s.open_artifact_reference(ArtifactReference { id, revision: None });
                },
            ));
        }
        if !files.files.is_empty() {
            list = list.child(label("Attachments", muted()));
        }
    }
    for file in &files.files {
        let id = file.attachment.id;
        let location = match file.source {
            MentionTarget::Message { parent: None, .. } => "Channel post".into(),
            MentionTarget::Message {
                parent: Some(root), ..
            } => format!("Thread #{root}"),
            MentionTarget::TaskComment { task, .. } => format!("Task #{task}"),
        };
        list = list.child(
            col()
                .key(format!("preview-channel-file-{id}"))
                .role("button")
                .focusable(true)
                .label(&file.attachment.name)
                .padding(6.0)
                .gap(2.0)
                .radius(6.0)
                .hover_fill(line())
                .child(label(&file.attachment.name, ink()).truncate())
                .child(
                    text(format!("{} · {location}", file.author))
                        .font(type_::LABEL)
                        .color(muted())
                        .truncate(),
                )
                .on_press(move |s: &mut State| s.preview_channel_file(id)),
        );
    }
    if files.next.is_some() {
        list = list.child(button(
            "more-channel-files",
            "Show more files",
            State::show_more_channel_files,
        ));
    }
    if files.files.is_empty() && matching_artifacts.is_empty() {
        list = list.child(label(
            if query.is_empty() {
                "No files posted yet."
            } else {
                "No matching files."
            },
            muted(),
        ));
    }
    pane.child(
        text_input(&files.query, type_::BODY)
            .key("channel-file-query")
            .label("Search files")
            .placeholder("Search files", muted())
            .h(36.0)
            .px(8.0)
            .color(ink())
            .border(1.0, line())
            .radius(6.0)
            .on_edit(|s: &mut State| &mut s.channel_files.as_mut().unwrap().query)
            .on_input_change(|s: &mut State, _| s.search_channel_files()),
    )
    .child(list)
}

fn channel_details(s: &State, channel: &Channel) -> El {
    let id = channel.id;
    let pane = col()
        .w(320.0)
        .h_full()
        .min_h(0.0)
        .padding(16.0)
        .gap(12.0)
        .border_sides([0.0, 0.0, 0.0, 1.0], line())
        .child(
            row()
                .gap(8.0)
                .items_center()
                .child(
                    text("Channel details")
                        .font(type_::TITLE)
                        .color(ink())
                        .grow(1.0),
                )
                .child(button(
                    "close-channel-details",
                    "Close",
                    State::toggle_channel_details,
                )),
        );
    if let Some((_, artifacts)) = s
        .announcement_picker
        .as_ref()
        .filter(|(channel, _)| *channel == id)
    {
        let mut choices = col()
            .key("announcement-picker")
            .grow(1.0)
            .min_h(0.0)
            .gap(6.0)
            .scroll(ScrollSpec::default());
        for artifact in artifacts {
            let artifact_id = artifact.id;
            choices = choices.child(button(
                format!("choose-announcement-{artifact_id}"),
                &artifact.title,
                move |s| s.set_channel_announcement(id, Some(artifact_id)),
            ));
        }
        if artifacts.is_empty() {
            choices = choices.child(label(
                "Publish an artifact in this channel to use it as an announcement.",
                muted(),
            ));
        }
        let mut actions = row().gap(8.0).flex_wrap();
        if channel.announcement.is_some() {
            actions = actions.child(button(
                "clear-channel-announcement",
                "Clear announcement",
                move |s| s.set_channel_announcement(id, None),
            ));
        }
        return pane
            .key("channel-announcement-details")
            .child(label("Choose an announcement", ink()))
            .child(choices)
            .child(
                actions.child(button("cancel-announcement-picker", "Cancel", |s| {
                    s.announcement_picker = None
                })),
            );
    }
    if let Some(edit) = s.channel_edits.get(&id) {
        pane.child(label("Name", ink()))
            .child(
                text_input(&edit.name, type_::BODY)
                    .key("edit-channel-name")
                    .label("Channel name")
                    .color(ink())
                    .h(36.0)
                    .px(8.0)
                    .border(1.0, line())
                    .radius(6.0)
                    .on_edit(move |s: &mut State| &mut s.channel_edits.get_mut(&id).unwrap().name)
                    .on_submit(|s: &mut State, _| s.save_channel_details()),
            )
            .child(label("Description", ink()))
            .child(
                text_input(&edit.description, type_::BODY)
                    .key("edit-channel-description")
                    .label("Channel description")
                    .color(ink())
                    .min_h(36.0)
                    .padding(8.0)
                    .border(1.0, line())
                    .radius(6.0)
                    .on_edit(move |s: &mut State| {
                        &mut s.channel_edits.get_mut(&id).unwrap().description
                    }),
            )
            .child(
                row()
                    .gap(8.0)
                    .child(button(
                        "save-channel-details",
                        "Save",
                        State::save_channel_details,
                    ))
                    .child(button("cancel-channel-details", "Cancel", move |s| {
                        s.channel_edits.remove(&id);
                        s.error = None;
                    })),
            )
    } else {
        let pane = pane
            .child(text(channel.label()).font(type_::TITLE).color(ink()))
            .child(label(
                if channel.description.is_empty() {
                    "No description yet."
                } else {
                    &channel.description
                },
                muted(),
            ));
        let mut pane = pane;
        if channel.direct_handle.is_none() && !channel.archived {
            pane = pane.child(button(
                "choose-channel-announcement",
                if channel.announcement.is_some() {
                    "Change announcement"
                } else {
                    "Set announcement"
                },
                move |s| s.choose_channel_announcement(id),
            ));
        }
        let pinned = channel.pinned;
        let activity_muted = s.muted_channels.contains(&id);
        let unread = s
            .unread
            .iter()
            .any(|entry| entry.channel_id == id && entry.parent_id.is_none());
        let mut pane = pane
            .child(button(
                "pin-channel",
                if pinned {
                    "Unpin channel"
                } else {
                    "Pin channel"
                },
                move |s| s.set_channel_pinned(id, !pinned),
            ))
            .child(button(
                "mute-channel-activity",
                if activity_muted {
                    "Unmute activity"
                } else {
                    "Mute activity"
                },
                move |s| s.set_activity_muted(id, !activity_muted),
            ))
            .child(button(
                "toggle-channel-read",
                if unread {
                    "Mark as read"
                } else {
                    "Mark as unread"
                },
                move |s| {
                    if unread {
                        s.mark_channel_read(id);
                    } else {
                        s.mark_unread_from(id, None, None);
                    }
                },
            ));
        pane = pane.child(desktop_attention::channel_notification_controls(s, id));
        if !s.sidebar_sections.is_empty() {
            let mut choices = row().gap(4.0).scroll_x();
            for (section, name) in std::iter::once((None, "Channels")).chain(
                s.sidebar_sections
                    .iter()
                    .map(|section| (Some(section.id), section.name.as_str())),
            ) {
                let choice = button(
                    format!("place-channel-{}", section.unwrap_or(0)),
                    name,
                    move |s| s.place_channel(id, section),
                );
                choices = choices.child(if !channel.pinned && channel.sidebar_section == section {
                    choice.fill(selected_color())
                } else {
                    choice
                });
            }
            pane = pane
                .child(text("Sidebar section").font(type_::LABEL).color(muted()))
                .child(choices);
        }
        if let Some(handle) = &channel.direct_handle {
            return pane.child(label(format!("@{handle}"), muted()));
        }
        if s.channel_action == Some(ChannelAction::Delete) {
            return pane
                .child(label(format!("Delete {}?", channel.label()), ink()))
                .child(label("The channel, its conversation, and its drafts will disappear from the workspace. This cannot be undone.", muted()))
                .child(row().gap(8.0)
                    .child(button("cancel-channel-delete", "Cancel", |s| s.channel_action = None))
                    .child(button("confirm-channel-delete", "Delete channel", State::confirm_channel_delete)));
        }
        let can_delete = s.channels.iter().any(|other| other.id < id);
        let delete_button = || {
            button_face("delete-channel", "Delete channel").on_press_tx(|s: &mut State, tx| {
                s.channel_action = Some(ChannelAction::Delete);
                tx.scroll_into_view("confirm-channel-delete");
            })
        };
        if channel.archived {
            let pane = pane.child(button("unarchive-channel", "Unarchive channel", |s| {
                s.set_active_archived(false)
            }));
            let pane = if can_delete {
                pane.child(delete_button())
            } else {
                pane
            };
            return pane.child(channel_member_controls(s, channel));
        }
        if s.channel_action == Some(ChannelAction::Archive) {
            return pane.child(label("Archive this channel?", ink())).child(
                row()
                    .gap(8.0)
                    .child(button("cancel-channel-archive", "Cancel", |s| {
                        s.channel_action = None
                    }))
                    .child(button("confirm-channel-archive", "Archive", |s| {
                        s.set_active_archived(true)
                    })),
            );
        }
        let pane = pane
            .child(
                button_face("edit-channel-details", "Edit").on_press_tx(|s: &mut State, tx| {
                    s.edit_channel_details();
                    tx.focus_when_shown("edit-channel-name", true);
                }),
            )
            .child(button("archive-channel", "Archive channel", |s| {
                s.channel_action = Some(ChannelAction::Archive)
            }))
            .child(button(
                "change-channel-visibility",
                if channel.private {
                    "Make public"
                } else {
                    "Make private"
                },
                {
                    let private = channel.private;
                    move |s| s.change_channel_visibility(id, !private)
                },
            ));
        let pane = if can_delete {
            pane.child(delete_button())
        } else {
            pane
        };
        pane.child(channel_member_controls(s, channel))
    }
}

fn channel_member_controls(s: &State, channel: &Channel) -> El {
    let id = channel.id;
    let roster = s
        .channel_members_panel
        .as_ref()
        .filter(|(shown, _)| *shown == id);
    let mut pane = col().gap(4.0).child(
        button("show-channel-members", "Members", move |s| {
            s.toggle_channel_members_panel(id);
        })
        .expanded(roster.is_some()),
    );
    let Some((_, members)) = roster else {
        return pane;
    };
    for member in members.iter().filter(|member| member.joined) {
        let name = if member.admin && member.id != s.local_member.id {
            format!("{} (admin)", member.name)
        } else {
            member.name.clone()
        };
        let mut entry = row().gap(8.0).child(label(name, ink()).grow(1.0));
        if !channel.archived && member.id != s.local_member.id {
            let admin = member.admin;
            let member = member.id;
            entry = entry
                .child(button(
                    format!("toggle-channel-role-{member}"),
                    if admin { "Make member" } else { "Make admin" },
                    move |s| s.change_channel_role(id, member, !admin),
                ))
                .child(button(
                    format!("remove-channel-member-{member}"),
                    "Remove",
                    move |s| {
                        s.change_channel_member(id, member, false);
                    },
                ));
        }
        pane = pane.child(entry);
    }
    if !channel.archived {
        for agent in s.agents.iter().filter(|agent| {
            !members
                .iter()
                .any(|member| member.id == agent.member.id && member.joined)
        }) {
            let member = agent.member.id;
            pane = pane.child(button(
                format!("add-channel-member-{member}"),
                &format!("Add @{}", agent.handle),
                move |s| {
                    s.change_channel_member(id, member, true);
                },
            ));
        }
    }
    pane
}

fn agent_runtime_form(edit: &AgentRuntimeEdit, handle: &str) -> El {
    let wake_toggle =
        |key: &str, title: &str, selected: bool, field: fn(&mut AgentRuntimeEdit) -> &mut bool| {
            button_face(key, title)
                .role("checkbox")
                .checked(selected)
                .fill(if selected {
                    selected_color()
                } else {
                    Color::TRANSPARENT
                })
                .on_press(move |s: &mut State| {
                    let value = field(s.runtime_edit.as_mut().unwrap());
                    *value = !*value;
                })
        };
    let input = |key: &str, title: &str, value: &TextEdit| {
        text_input(value, type_::BODY)
            .key(key)
            .label(title)
            .color(ink())
            .min_h(34.0)
            .px(8.0)
            .border(1.0, line())
            .radius(6.0)
    };
    let mut presets = row()
        .gap(4.0)
        .flex_wrap()
        .role("group")
        .label("OAR runtime");
    for spec in raft_rune::oar::RUNTIMES {
        let selected = edit.runtime_kind == spec.id;
        let id = spec.id;
        presets = presets.child(
            button_face(format!("runtime-preset-{id}"), spec.display_name)
                .role("radio")
                .checked(selected)
                .fill(if selected {
                    selected_color()
                } else {
                    Color::TRANSPARENT
                })
                .on_press(move |s: &mut State| {
                    if let Some(edit) = &mut s.runtime_edit {
                        edit.runtime_kind = id.to_owned();
                        if id != "custom"
                            && let Some(found) = raft_rune::oar::discover_installations()
                                .into_iter()
                                .find(|item| item.id == id && item.installed)
                            && let Some(exe) = found.executable
                        {
                            edit.program.replace_text(&exe);
                        }
                    }
                }),
        );
    }
    let mut form = col()
        .gap(8.0)
        .padding(12.0)
        .border(1.0, line())
        .radius(6.0)
        .child(label(format!("Runtime settings for @{handle}"), ink()))
        .child(label("OAR runtime harness", ink()))
        .child(presets)
        .child(label("Model (optional)", ink()))
        .child(
            input("runtime-model", "Runtime model", &edit.model)
                .single_line()
                .on_edit(|s: &mut State| &mut s.runtime_edit.as_mut().unwrap().model),
        )
        .child(label("Executable", ink()))
        .child(
            input("runtime-program", "Runtime executable", &edit.program)
                .single_line()
                .on_edit(|s: &mut State| &mut s.runtime_edit.as_mut().unwrap().program),
        )
        .child(label("Working directory (optional)", ink()))
        .child(
            input("runtime-directory", "Working directory", &edit.directory)
                .single_line()
                .on_edit(|s: &mut State| &mut s.runtime_edit.as_mut().unwrap().directory),
        )
        .child(label("Arguments (one per line)", ink()))
        .child(
            input("runtime-arguments", "Runtime arguments", &edit.arguments)
                .min_h(60.0)
                .max_h(128.0)
                .on_edit(|s: &mut State| &mut s.runtime_edit.as_mut().unwrap().arguments),
        )
        .child(label("Wake on", ink()))
        .child(
            row()
                .gap(8.0)
                .scroll_x()
                .child(wake_toggle(
                    "wake-on-direct",
                    "Direct messages",
                    edit.wake_on_direct,
                    |e| &mut e.wake_on_direct,
                ))
                .child(wake_toggle(
                    "wake-on-mention",
                    "Channel mentions",
                    edit.wake_on_mention,
                    |e| &mut e.wake_on_mention,
                ))
                .child(wake_toggle(
                    "wake-on-assignment",
                    "Task assignments",
                    edit.wake_on_assignment,
                    |e| &mut e.wake_on_assignment,
                )),
        )
        .child(
            row()
                .gap(8.0)
                .scroll_x()
                .child(wake_toggle(
                    "wake-on-thread",
                    "Followed threads",
                    edit.wake_on_thread_reply,
                    |e| &mut e.wake_on_thread_reply,
                ))
                .child(wake_toggle(
                    "wake-on-task-comment",
                    "Followed tasks",
                    edit.wake_on_task_comment,
                    |e| &mut e.wake_on_task_comment,
                ))
                .child(wake_toggle(
                    "wake-on-reminder",
                    "Reminders",
                    edit.wake_on_reminder,
                    |e| &mut e.wake_on_reminder,
                ))
                .child(wake_toggle(
                    "wake-on-artifact",
                    "Artifact feedback",
                    edit.wake_on_artifact,
                    |e| &mut e.wake_on_artifact,
                )),
        )
        .child(
            row()
                .gap(8.0)
                .child(button(
                    "save-agent-runtime",
                    "Save runtime",
                    State::save_agent_runtime,
                ))
                .child(button("read-agent-log", "View log", State::read_agent_log))
                .child(button("cancel-agent-runtime", "Close", |s| {
                    s.runtime_edit = None;
                    s.error = None;
                })),
        );
    if let Some(log) = &edit.log {
        let log = if log.is_empty() {
            "No worker output yet."
        } else {
            log.as_str()
        };
        form = form.child(
            col()
                .max_h(200.0)
                .scroll(ScrollSpec::default())
                .child(label(log, ink())),
        );
    }
    form
}

fn agent_profile_form(edit: &AgentProfileEdit) -> El {
    let input = |key: &str, title: &str, value: &TextEdit| {
        text_input(value, type_::BODY)
            .key(key)
            .label(title)
            .color(ink())
            .min_h(34.0)
            .px(8.0)
            .border(1.0, line())
            .radius(6.0)
    };
    let mut form = col().gap(8.0).padding(12.0).border(1.0, line()).radius(6.0);
    if edit.original.is_none() {
        form = form.child(label("Handle", ink())).child(
            input("agent-profile-handle", "Agent handle", &edit.handle)
                .single_line()
                .on_edit(|s: &mut State| &mut s.agent_profile_edit.as_mut().unwrap().handle),
        );
    } else if let Some(agent) = &edit.original {
        form = form.child(label(format!("@{}", agent.handle), muted()));
    }
    form.child(label("Agent display name", ink()))
        .child(
            input("agent-profile-name", "Agent display name", &edit.name)
                .single_line()
                .on_edit(|s: &mut State| &mut s.agent_profile_edit.as_mut().unwrap().name),
        )
        .child(label("Description (optional)", ink()))
        .child(
            input(
                "agent-profile-description",
                "Agent description",
                &edit.description,
            )
            .min_h(60.0)
            .max_h(112.0)
            .on_edit(|s: &mut State| &mut s.agent_profile_edit.as_mut().unwrap().description),
        )
        .child(
            row()
                .gap(8.0)
                .child(button(
                    "save-agent-profile",
                    if edit.original.is_some() {
                        "Save profile"
                    } else {
                        "Register"
                    },
                    State::save_agent_profile,
                ))
                .child(button("cancel-agent-profile", "Cancel", |s| {
                    s.agent_profile_edit = None;
                    s.error = None;
                })),
        )
}

fn profile_page(s: &State, draft: &TextEdit) -> El {
    let mut send_keys = row().gap(4.0).role("group").label("Send messages with");
    for (enabled, key, title) in [
        (false, "send-key-enter", "Enter"),
        (true, "send-key-modifier", MODIFIER_ENTER),
    ] {
        let selected = enabled == s.send_with_modifier;
        send_keys = send_keys.child(
            button_face(key, title)
                .role("radio")
                .checked(selected)
                .fill(if selected {
                    selected_color()
                } else {
                    Color::TRANSPARENT
                })
                .on_press(move |s: &mut State| s.set_send_with_modifier(enabled)),
        );
    }
    let mut page = col()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .scroll(ScrollSpec::default())
        .padding(24.0)
        .gap(16.0)
        .child(text("Profile").font(type_::TITLE).color(ink()))
        .child(label("Display name", ink()))
        .child(
            text_input(draft, type_::BODY)
                .key("profile-display-name")
                .label("Display name")
                .single_line()
                .w(320.0)
                .h(36.0)
                .px(8.0)
                .color(ink())
                .border(1.0, line())
                .radius(6.0)
                .on_edit(|s: &mut State| s.profile_edit.as_mut().unwrap())
                .on_submit(|s: &mut State, _| s.save_profile()),
        )
        .child(
            row()
                .gap(8.0)
                .items_center()
                .flex_wrap()
                .child(
                    button("save-profile", "Save", State::save_profile)
                        .fill(desktop_theme::attention_color()),
                )
                .child(button("cancel-profile", "Cancel", |s| {
                    s.profile_edit = None;
                    s.error = None;
                }))
                .child(
                    row()
                        .gap(8.0)
                        .items_center()
                        .child(label("Send messages with", ink()))
                        .child(send_keys),
                ),
        )
        .child(
            row()
                .gap(8.0)
                .items_center()
                .flex_wrap()
                .child(label("Appearance", ink()))
                .child(desktop_theme::controls(s)),
        )
        .child(
            col()
                .gap(6.0)
                .child(
                    row()
                        .gap(8.0)
                        .items_center()
                        .flex_wrap()
                        .child(label("Message text size", ink()))
                        .child(desktop_theme::message_text_controls(s)),
                )
                .child(
                    markdown_body(
                        s,
                        s.active,
                        "I’ve added the **review notes** to the thread.",
                    )
                    .key("message-text-preview"),
                ),
        )
        .child(desktop_attention::notification_controls(s))
        .child(
            col()
                .gap(6.0)
                .child(label("Workspace theme", ink()))
                .child(desktop_theme::theme_controls(s)),
        );
    if let Some(error) = &s.error {
        page = page.child(label(error.clone(), desktop_theme::danger_strong()));
    }
    row()
        .w_full()
        .h_full()
        .fill(paper())
        .child(sidebar(s))
        .child(page)
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    desktop_theme::with_theme(
        s.appearance_mode,
        s.workspace_theme,
        cx.system_dark(),
        || {
            let shell = row()
                .w_full()
                .h_full()
                .child(desktop_theme::frame_rail(s))
                .child(workspace_view(s, cx).grow(1.0).min_w(0.0));
            let root = col().w_full().h_full().child(shell);
            match &s.attachment_preview {
                Some(preview) => root.child(desktop_attachment_preview::overlay(s, preview)),
                None => root,
            }
        },
    )
}

fn workspace_view(s: &State, cx: &mut Cx<State>) -> El {
    if s.showing_shortcuts {
        return desktop_shortcuts::view(s);
    }
    if let Some(picker) = &s.workspace_picker {
        return desktop_workspaces::view(s, picker);
    }
    let channel = s
        .channels
        .iter()
        .find(|channel| channel.id == s.active)
        .unwrap();
    if let Some(search) = &s.search {
        return search_page(s, search, channel);
    }
    if let Some(draft) = &s.profile_edit {
        return profile_page(s, draft);
    }
    if let Some(members) = &s.members_page {
        return desktop_members::view(s, members);
    }
    if let Some(computer) = &s.computer_page {
        return desktop_computers::view(s, computer);
    }
    if s.showing_inbox {
        return inbox_page(s);
    }
    if let Some(artifacts) = &s.artifacts_page {
        return desktop_artifacts::view(s, artifacts);
    }
    if let Some(saved) = &s.saved_list {
        return saved_page(s, saved);
    }
    if let Some(tasks) = &s.workspace_tasks {
        return workspace_tasks_page(s, tasks, cx);
    }
    if let Some(drafts) = &s.draft_list {
        return drafts_page(s, drafts);
    }
    let mut timeline = col()
        .key(format!("timeline-{}", s.active))
        .grow(1.0)
        .min_h(0.0)
        .gap(20.0)
        .padding(24.0)
        .scroll(ScrollSpec::stick_bottom());
    if s.messages.is_empty() {
        timeline = timeline.child(label("No messages yet.", muted()));
    }
    if s.channel_history.has_older {
        timeline = timeline.child(history_button("channel", None, HistoryDirection::Older));
    }
    for post in &s.messages {
        timeline = timeline.child(message(s, post, true));
    }
    if s.channel_history.has_newer {
        timeline = timeline.child(history_next("channel", None));
    }
    let mut conversation = col().grow(1.0).min_w(0.0).h_full().child(
        row()
            .h(60.0)
            .px(24.0)
            .items_center()
            .border_sides([0.0, 0.0, 1.0, 0.0], line())
            .child(
                text(channel.label())
                    .font(type_::TITLE)
                    .color(ink())
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            )
            .child(
                button_face("show-search", "Search")
                    .label("Search this channel")
                    .shortcut_hint(desktop_shortcuts::find_hint())
                    .on_press_tx(|s: &mut State, tx| {
                        s.open_search(false, tx);
                    }),
            )
            .child(desktop_forward_bundles::start_button(s, None))
            .child(button("show-tasks", "Tasks", |s| {
                s.thread = None;
                s.channel_files = None;
                s.showing_channel_details = false;
                s.showing_tasks = !s.showing_tasks;
            }))
            .child(button(
                "show-channel-files",
                "Files",
                State::toggle_channel_files,
            ))
            .child(button(
                "show-channel-details",
                "Details",
                State::toggle_channel_details,
            )),
    );
    if let Some(announcement) = &channel.announcement {
        let reference = ArtifactReference {
            id: announcement.artifact,
            revision: None,
        };
        conversation = conversation.child(
            row()
                .px(24.0)
                .gap(8.0)
                .items_center()
                .child(label("Announcement", muted()))
                .child(
                    button("open-channel-announcement", &announcement.title, move |s| {
                        s.open_artifact_reference(reference)
                    })
                    .grow(1.0)
                    .min_w(0.0),
                ),
        );
    }
    conversation = conversation.child(timeline);
    if let Some(error) = &s.error {
        conversation = conversation.child(row().px(24.0).child(label(error.clone(), ink())));
    }
    if let Some(controls) = desktop_forward_bundles::controls(s, None) {
        conversation = conversation.child(controls);
    }
    conversation = conversation.child(col().padding(16.0).child(composer(
        s,
        None,
        &format!("Message {}", channel.label()),
    )));
    let mut root = row()
        .w_full()
        .h_full()
        .fill(paper())
        .child(sidebar(s))
        .child(conversation);
    if let Some(files) = &s.channel_files {
        root = root.child(channel_files_panel(s, files));
    } else if s.showing_channel_details {
        root = root.child(channel_details(s, channel));
    } else if s.showing_tasks {
        root = root.child(tasks_panel(s));
    } else if let Some(id) = s.thread {
        let followed = s.followed_threads.iter().any(|entry| entry.root_id == id);
        let mut thread_actions = row()
            .gap(8.0)
            .px(16.0)
            .flex_wrap()
            .child(desktop_forward_bundles::start_button(s, Some(id)))
            .child(button(
                "toggle-thread-follow",
                if followed { "Unfollow" } else { "Follow" },
                move |s| s.set_thread_followed(id, !followed),
            ));
        if followed {
            thread_actions =
                thread_actions.child(button("mark-thread-unread", "Mark unread", move |s| {
                    s.mark_thread_unread(id)
                }));
        }
        if s.thread_outline_available {
            let mut toggle = button(
                "toggle-thread-outline",
                "Timeline",
                State::toggle_thread_outline,
            );
            if s.thread_outline.is_some() {
                toggle = toggle.fill(selected_color());
            }
            thread_actions = thread_actions.child(toggle);
        }
        let mut thread = col()
            .key(format!("replies-{id}"))
            .grow(1.0)
            .min_h(0.0)
            .gap(18.0)
            .padding(16.0)
            .scroll(ScrollSpec::stick_bottom());
        if let Some(parent) = &s.thread_root {
            thread = thread.child(message(s, parent, false));
        }
        if s.thread_history.has_older {
            thread = thread.child(history_button("thread", Some(id), HistoryDirection::Older));
        }
        for reply in &s.replies {
            thread = thread.child(message(s, reply, false));
        }
        if s.thread_history.has_newer {
            thread = thread.child(history_next("thread", Some(id)));
        }
        let mut thread_panel = col()
            .w(320.0)
            .h_full()
            .on_key(move |s: &mut State, event, tx| s.thread_search_key(id, event, tx))
            .border_sides([0.0, 0.0, 0.0, 1.0], line())
            .child(
                row()
                    .h(60.0)
                    .px(16.0)
                    .gap(12.0)
                    .items_center()
                    .child(text("Thread").font(type_::TITLE).color(ink()).grow(1.0))
                    .child(
                        button_face("show-thread-search", "Search")
                            .label("Search this thread")
                            .shortcut_hint(desktop_shortcuts::find_hint())
                            .on_press_tx(move |s: &mut State, tx| {
                                s.open_scoped_search(Some(s.active), Some(id), tx)
                            }),
                    )
                    .child(button("close-thread", "Close", |s| {
                        s.thread = None;
                        s.thread_outline = None;
                        if s.forward_selection
                            .as_ref()
                            .is_some_and(|selection| selection.parent.is_some())
                        {
                            s.forward_selection = None;
                            s.forward = None;
                        }
                    })),
            )
            .child(thread_actions);
        if let Some(outline) = &s.thread_outline {
            thread_panel = thread_panel.child(desktop_thread_outline::view(s, outline));
        }
        thread_panel = thread_panel.child(thread);
        if let Some(controls) = desktop_forward_bundles::controls(s, Some(id)) {
            thread_panel = thread_panel.child(controls);
        }
        root = root.child(thread_panel.child(col().padding(16.0).child(composer(
            s,
            Some(id),
            "Reply in thread",
        ))));
    }
    root
}

fn history_button(key: &str, parent: Option<i64>, direction: HistoryDirection) -> El {
    let (suffix, title) = match direction {
        HistoryDirection::Older => ("older", "Older messages"),
        HistoryDirection::Newer => ("newer", "Newer messages"),
        HistoryDirection::Latest => ("latest", "Jump to latest"),
    };
    button_face(format!("{key}-history-{suffix}"), title)
        .on_press_tx(move |s: &mut State, tx| s.page_history(parent, direction, tx))
}

fn history_next(key: &str, parent: Option<i64>) -> El {
    row()
        .gap(8.0)
        .child(history_button(key, parent, HistoryDirection::Newer))
        .child(history_button(key, parent, HistoryDirection::Latest))
}

fn main() {
    let app = rune::App::new(AppSpec {
        min_size: Some((820.0, 480.0)),
        setup: Some(|state: &mut State, waker| {
            state.pdf_preview_waker = Some(waker.clone());
            state.images = ImageCache::new(waker);
            state.reload_workspace_avatar();
        }),
        poll: Some(State::poll_workspace),
        on_key: Some(State::window_shortcut),
        ..AppSpec::new("Raft", (1000.0, 700.0), State::init, view)
    });
    let handle = app.handle();
    app.on_focus(State::desktop_window_focus)
        .on_window(move |window| {
            let window = window.clone();
            handle.update(move |s, tx| s.attach_desktop_window(window, tx));
        })
        .run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use raft_rune::agent_runtime::log_path;
    use std::io::Write;

    #[test]
    fn workspace_events_wake_a_worker_and_failed_delivery_can_be_retried() {
        let directory = std::env::temp_dir().join(format!(
            "raft-wake-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let agent = db.register_agent("reviewer", "Reviewer").unwrap();
        let direct = db.open_direct_conversation(agent).unwrap();
        let old = db
            .post_message(direct, None, "Before enabling wakeups")
            .unwrap();
        let (program, arguments) = if cfg!(windows) {
            (
                "powershell.exe",
                "-NoProfile\n-NonInteractive\n-Command\n[Console]::WriteLine($env:RAFT_WAKE_TARGET); [Console]::WriteLine($env:RAFT_WAKE_KIND); if ($env:RAFT_WAKE_REMINDER_ID) { [Console]::WriteLine($env:RAFT_WAKE_REMINDER_ID); [Console]::WriteLine($env:RAFT_WAKE_REMINDER_REVISION) } elseif ($env:RAFT_WAKE_COMMENT_ID) { [Console]::WriteLine($env:RAFT_WAKE_COMMENT_ID) } else { [Console]::WriteLine($env:RAFT_WAKE_MESSAGE_ID + $env:RAFT_WAKE_TASK_ID) }; if (!(Test-Path -LiteralPath ready)) { exit 13 }",
            )
        } else {
            (
                "sh",
                "-c\nprintf '%s\\n' \"$RAFT_WAKE_TARGET\" \"$RAFT_WAKE_KIND\"; if [ -n \"$RAFT_WAKE_REMINDER_ID\" ]; then printf '%s\\n' \"$RAFT_WAKE_REMINDER_ID\" \"$RAFT_WAKE_REMINDER_REVISION\"; else printf '%s\\n' \"${RAFT_WAKE_COMMENT_ID:-$RAFT_WAKE_MESSAGE_ID$RAFT_WAKE_TASK_ID}\"; fi; test -f ready",
            )
        };
        db.save_agent_runtime(
            agent,
            &RuntimeConfig {
                program: program.into(),
                arguments: arguments.into(),
                directory: directory.to_str().unwrap().into(),
                wake_on_direct: true,
                wake_on_mention: true,
                wake_on_assignment: true,
                wake_on_thread_reply: true,
                wake_on_task_comment: true,
                wake_on_reminder: true,
                wake_on_artifact: false,
                ..RuntimeConfig::default()
            },
        )
        .unwrap();
        db.post_message_as(direct, None, "Agent's own post", agent)
            .unwrap();
        let general = db
            .channels()
            .unwrap()
            .iter()
            .find(|c| c.name == "general")
            .unwrap()
            .id;
        db.post_message(general, None, "An ordinary channel post")
            .unwrap();
        db.post_message(
            general,
            None,
            "`@reviewer` and mail@reviewer\n\n```\n@reviewer\n```\n\n> @reviewer\n\n[@reviewer](https://example.test)\n\n\\@reviewer",
        )
        .unwrap();
        db.post_message_as(general, None, "@reviewer from the agent itself", agent)
            .unwrap();
        let mut state = State::load(db).unwrap();
        state.test_worker_cli = Some(std::env::current_exe().unwrap());
        assert!(!state.poll_agent_wakes());

        let message = state
            .db
            .post_message(direct, Some(old), "Please review")
            .unwrap();
        assert!(state.poll_agent_wakes());
        let finish = |state: &mut State| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !state.poll_workers() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "worker failed to finish"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        finish(&mut state);
        assert!(state.worker_status[&agent].starts_with("Wakeup paused"));
        assert!(!state.poll_agent_wakes());
        let other_connection = Workspace::open(&path).unwrap();
        let next = other_connection
            .post_message(direct, None, "Next request")
            .unwrap();
        assert!(
            other_connection
                .pending_agent_wakes(None)
                .unwrap()
                .is_empty()
        );
        state
            .db
            .mark_read(agent, direct, Some(old), message)
            .unwrap();
        std::fs::write(directory.join("ready"), b"").unwrap();
        state.start_agent_worker(agent);
        assert!(state.error.is_none(), "{:?}", state.error);
        assert_eq!(
            state.workers[&agent].wake.as_ref().unwrap().message,
            Some(message)
        );
        finish(&mut state);
        assert_eq!(state.worker_status[&agent], "Finished");
        let log = std::fs::read_to_string(log_path(&path, agent)).unwrap();
        assert_eq!(
            log.lines().collect::<Vec<_>>(),
            [
                format!("dm:@reviewer:{old}"),
                "direct".into(),
                message.to_string()
            ]
        );
        assert!(state.poll_agent_wakes());
        assert_eq!(
            state.workers[&agent].wake.as_ref().unwrap().message,
            Some(next)
        );
        finish(&mut state);
        let deleted = other_connection
            .post_message(general, None, "@reviewer remove this")
            .unwrap();
        other_connection.delete_message(general, deleted).unwrap();
        let root = other_connection
            .post_message(general, None, "Review thread")
            .unwrap();
        let mention = other_connection
            .post_message(general, Some(root), "(_@REVIEWER_)")
            .unwrap();
        let follows = other_connection.followed_threads(agent).unwrap();
        assert!(
            follows
                .iter()
                .any(|follow| follow.root_id == root && follow.reason == "mentioned")
        );
        let repeated_mention = other_connection
            .post_message(general, Some(root), "@reviewer another request")
            .unwrap();
        let ordinary = other_connection
            .post_message(general, Some(root), "An ordinary reply")
            .unwrap();
        other_connection
            .post_message_as(general, Some(root), "The agent's own reply", agent)
            .unwrap();
        let task = other_connection
            .create_task(general, "Review request")
            .unwrap();
        assert!(
            other_connection
                .assign_task(general, task, None, Some(agent))
                .unwrap()
        );
        let comment = other_connection
            .post_task_comment(general, task, "An ordinary task comment")
            .unwrap();
        let mentioned = other_connection
            .post_task_comment(general, task, "@reviewer a mention in the same task")
            .unwrap();
        assert!(
            other_connection
                .assign_task(general, task, Some(agent), None)
                .unwrap()
        );
        assert!(
            other_connection
                .assign_task(general, task, None, Some(agent))
                .unwrap()
        );
        for (target, kind, source) in [
            (format!("#general:{root}"), "mention", mention),
            (format!("#general:{root}"), "mention", repeated_mention),
            (format!("#general:{root}"), "thread", ordinary),
            (format!("#general:#{task}"), "task_comment", comment),
            (format!("#general:#{task}"), "task_comment", mentioned),
            (format!("#general:#{task}"), "assignment", task),
        ] {
            assert!(state.poll_agent_wakes());
            finish(&mut state);
            let log = std::fs::read_to_string(log_path(&path, agent)).unwrap();
            assert_eq!(
                log.lines().collect::<Vec<_>>(),
                [target, kind.into(), source.to_string()]
            );
        }
        assert!(state.db.pending_agent_wakes(None).unwrap().is_empty());
        let new_task = other_connection
            .create_task(general, "A task the agent has not followed")
            .unwrap();
        let directed = other_connection
            .post_task_comment(general, new_task, "@reviewer could you check this?")
            .unwrap();
        let event = other_connection
            .pending_agent_wakes(Some(agent))
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(event.task, Some(new_task));
        assert_eq!(event.comment, Some(directed));
        other_connection
            .set_task_followed(agent, general, new_task, false)
            .unwrap();
        other_connection
            .post_task_comment(general, new_task, "Reply after unfollowing")
            .unwrap();
        assert!(state.db.pending_agent_wakes(None).unwrap().is_empty());
        other_connection
            .post_message(general, Some(root), "Reply before unfollowing")
            .unwrap();
        let cancelled = other_connection
            .pending_agent_wakes(Some(agent))
            .unwrap()
            .pop()
            .unwrap();
        other_connection
            .set_thread_followed(agent, general, root, false)
            .unwrap();
        assert!(
            !other_connection
                .pause_failed_agent_wake(&cancelled)
                .unwrap()
        );
        other_connection
            .post_message(general, Some(root), "Reply after unfollowing")
            .unwrap();
        assert!(state.db.pending_agent_wakes(None).unwrap().is_empty());
        let reminder = other_connection
            .schedule_reminder(agent, "Review reminder", reminders::now() - 1, None, None)
            .unwrap();
        assert!(state.poll_reminders().unwrap());
        assert!(state.poll_agent_wakes());
        let wake = state.workers[&agent].wake.as_ref().unwrap();
        let revision = wake.reminder_revision.unwrap();
        finish(&mut state);
        let log = std::fs::read_to_string(log_path(&path, agent)).unwrap();
        assert_eq!(
            log.lines().collect::<Vec<_>>(),
            [
                format!("reminder:{reminder}"),
                "reminder".into(),
                reminder.to_string(),
                revision.to_string()
            ]
        );
        assert_eq!(
            other_connection.reminder(agent, reminder).unwrap().status,
            "fired"
        );
        assert!(state.db.pending_agent_wakes(None).unwrap().is_empty());
        drop(other_connection);
        drop(state);
        std::fs::remove_dir_all(directory).unwrap();
    }
    use rune::{Env, Ime, Runtime};

    #[test]
    fn an_external_alert_appears_in_the_desktop_inbox() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let mut state = State::load(Workspace::open(&path).unwrap()).unwrap();
        state.show_inbox();
        state.inbox_view = InboxView::Unread;
        let mut rt = Runtime::new(
            state,
            view,
            (1000.0, 700.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        rt.poll = Some(State::poll_workspace);
        rt.frame(0.0);
        let writer = Workspace::open(&path).unwrap();
        let member = rt.state.local_member.id;
        let details = "See the compiler log.";
        let alert = writer
            .trigger_reminder(
                member,
                reminders::ReminderTrigger {
                    key: "build.failed",
                    title: "Build failed",
                    details: Some(details),
                    level: reminders::TriggerLevel::Wake,
                    merge_seconds: 600,
                    anchor: None,
                },
                reminders::now(),
            )
            .unwrap();
        let id = alert.reminder.unwrap();
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.find(&format!("reminder-{id}")).is_some());
        assert_eq!(
            rt.state.reminders[0].trigger_details.as_deref(),
            Some(details)
        );
        assert!(rt.find(&format!("reminder-details-{id}")).is_some());
        let (x, y) = rt.find(&format!("finish-reminder-{id}")).unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert!(rt.find(&format!("reminder-{id}")).is_none());
        assert_eq!(writer.reminder(member, id).unwrap().status, "acknowledged");
        let press = |rt: &mut Runtime<State>, key: &str| {
            let (x, y) = rt.find(key).unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, "inbox-reminders");
        press(&mut rt, "toggle-finished-reminders");
        assert!(rt.find(&format!("reminder-{id}")).is_some());
        assert!(rt.find(&format!("snooze-reminder-{id}")).is_none());
        press(&mut rt, &format!("toggle-reminder-history-{id}"));
        assert!(rt.find(&format!("reminder-history-{id}")).is_some());
        let (_, history) = rt.state.reminder_history.as_ref().unwrap();
        assert_eq!(history.last().unwrap().kind, "acknowledged");
    }

    #[test]
    fn reminders_link_back_to_thread_replies_and_clear_after_dismissal() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let root = db
            .post_message(channel, None, "Release discussion")
            .unwrap();
        let reply = db
            .post_message(channel, Some(root), "Check the release tomorrow")
            .unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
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
        press(&mut rt, &format!("thread-{root}"));
        press(&mut rt, &format!("remind-message-false-{reply}"));
        assert_eq!(
            rt.state.reminder_draft.as_ref().unwrap().title.text,
            "Check the release tomorrow"
        );
        press(&mut rt, "schedule-reminder");
        let reminder = rt
            .state
            .reminders
            .first()
            .unwrap_or_else(|| panic!("Reminder was not saved: {:?}", rt.state.error));
        let id = reminder.id;
        let revision = reminder.revision;
        let due = reminder.due_at;
        assert_eq!(reminder.anchor.unwrap().message, reply);
        press(&mut rt, &format!("edit-reminder-{id}"));
        assert_eq!(
            rt.state.reminder_draft.as_ref().unwrap().title.text,
            "Check the release tomorrow"
        );
        rt.update(|s, _| {
            s.reminder_draft.as_mut().unwrap().title = TextEdit::new("Check the updated release");
        });
        press(&mut rt, "save-reminder-edit");
        let edited = &rt.state.reminders[0];
        assert_eq!(edited.title, "Check the updated release");
        assert_eq!(edited.due_at, due);
        assert_eq!(edited.revision, revision + 1);
        assert_eq!(edited.anchor.unwrap().message, reply);
        let revision = edited.revision;
        rt.update(|s, _| {
            s.change_reminder(id, revision, ReminderChange::Snooze(reminders::now() - 1));
            assert!(s.poll_reminders().unwrap());
        });
        press(&mut rt, "inbox-unread");
        assert!(rt.find(&format!("reminder-{id}")).is_some());
        press(&mut rt, &format!("reminder-source-{id}"));
        assert_eq!(rt.state.thread, Some(root));
        assert!(rt.find(&format!("post-false-{reply}")).is_some());
        press(&mut rt, "show-inbox");
        press(&mut rt, &format!("snooze-reminder-{id}"));
        assert!(rt.find(&format!("reminder-{id}")).is_none());
        let revision = rt.state.reminders[0].revision;
        rt.update(|s, _| {
            s.change_reminder(id, revision, ReminderChange::Snooze(reminders::now() - 1));
            assert!(s.poll_reminders().unwrap());
        });
        press(&mut rt, &format!("finish-reminder-{id}"));
        assert!(rt.state.reminders.is_empty());
        assert_eq!(
            rt.state
                .db
                .reminder(rt.state.local_member.id, id)
                .unwrap()
                .status,
            "acknowledged"
        );
        press(&mut rt, "inbox-reminders");
        press(&mut rt, "new-reminder");
        press(&mut rt, "reminder-title");
        rt.ime(Ime::Commit("Review regularly".into()));
        press(&mut rt, "reminder-repeat");
        rt.ime(Ime::Commit("30".into()));
        press(&mut rt, "schedule-reminder");
        assert_eq!(rt.state.reminders[0].title, "Review regularly");
        assert_eq!(rt.state.reminders[0].repeat, Some(Repeat::Interval(1800)));
        press(&mut rt, "new-reminder");
        press(&mut rt, "reminder-title");
        rt.ime(Ime::Commit("Daily check-in".into()));
        press(&mut rt, "reminder-calendar");
        press(&mut rt, "reminder-calendar-rule");
        rt.ime(Ime::Commit("daily@09:00".into()));
        press(&mut rt, "schedule-reminder");
        let daily = rt
            .state
            .reminders
            .iter()
            .find(|reminder| reminder.title == "Daily check-in")
            .unwrap();
        assert_eq!(
            daily.repeat.as_ref().unwrap().label(),
            format!("daily at 09:00 {}", reminders::system_zone())
        );
    }

    #[test]
    fn show_more_search_results_uses_the_submitted_query_and_preserves_unread() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let agent = db.register_agent("reviewer", "Reviewer").unwrap();
        let mut initial = 0;
        for index in 0..SEARCH_PAGE_SIZE + 3 {
            let id = db
                .post_message_as(channel, None, &format!("Progress report {index}"), agent)
                .unwrap();
            if index == 0 {
                initial = id;
            }
        }
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1000.0, 700.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        rt.update(|s, tx| {
            s.open_search(true, tx);
            s.search
                .as_mut()
                .unwrap()
                .query
                .replace_text("Progress report");
            s.run_search();
        });
        rt.frame(0.0);
        assert_eq!(
            rt.state
                .search
                .as_ref()
                .unwrap()
                .hits
                .as_ref()
                .unwrap()
                .len(),
            SEARCH_PAGE_SIZE as usize
        );
        assert!(rt.find(&format!("search-hit-{initial}")).is_none());
        rt.update(|s, tx| {
            s.search
                .as_mut()
                .unwrap()
                .query
                .replace_text("Unsubmitted text");
            tx.scroll_into_view("show-more-search-results");
        });
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        let (x, y) = rt.find("show-more-search-results").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        let search = rt.state.search.as_ref().unwrap();
        assert_eq!(search.query.text, "Unsubmitted text");
        assert_eq!(
            search.hits.as_ref().unwrap().len(),
            (SEARCH_PAGE_SIZE + 3) as usize
        );
        assert!(rt.find(&format!("search-hit-{initial}")).is_some());
        assert!(rt.find("show-more-search-results").is_none());
        assert_eq!(rt.state.unread[0].count, i64::from(SEARCH_PAGE_SIZE + 3));
        let mut new_id = None;
        rt.update(|s, _| {
            new_id = Some(
                s.db.post_message_as(channel, None, "Progress report updated", agent)
                    .unwrap(),
            );
            s.refresh_workspace_views().unwrap();
        });
        let hits = rt.state.search.as_ref().unwrap().hits.as_ref().unwrap();
        assert_eq!(hits.len(), (SEARCH_PAGE_SIZE + 4) as usize);
        assert_eq!(hits.iter().filter(|hit| Some(hit.id) == new_id).count(), 1);
    }

    #[test]
    fn desktop_message_edit_conflict_preserves_the_draft_and_checks_again_on_save() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let writer = Workspace::open(&path).unwrap();
        let channel = db.channels().unwrap()[0].id;
        let id = db.post_message(channel, None, "Original").unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1100.0, 820.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            for _ in 0..18 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, &format!("edit-true-{id}"));
        rt.update(|s, _| {
            s.message_edit
                .as_mut()
                .unwrap()
                .draft
                .replace_text("My draft")
        });
        assert!(
            writer
                .edit_message(channel, id, "Original", "External update")
                .unwrap()
        );
        press(&mut rt, "save-message-edit");
        assert!(rt.find("message-edit-conflict").is_some());
        let edit = rt.state.message_edit.as_ref().unwrap();
        assert_eq!(edit.conflict.as_deref(), Some("External update"));
        assert_eq!(edit.draft.text, "My draft");

        assert!(
            writer
                .edit_message(channel, id, "External update", "Another update")
                .unwrap()
        );
        press(&mut rt, "continue-message-edit");
        assert_eq!(
            rt.state.message_edit.as_ref().unwrap().draft.text,
            "My draft"
        );
        press(&mut rt, "save-message-edit");
        assert_eq!(
            rt.state.message_edit.as_ref().unwrap().conflict.as_deref(),
            Some("Another update")
        );
        press(&mut rt, "continue-message-edit");
        press(&mut rt, "save-message-edit");
        assert!(rt.state.message_edit.is_none());
        assert_eq!(
            writer.message_at(channel, None, id).unwrap().unwrap().body,
            "My draft"
        );
    }

    #[test]
    fn desktop_shortcuts_route_find_to_the_focused_conversation() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let other = db.create_channel("Design").unwrap();
        let root = db.post_message(channel, None, "Planning roadmap").unwrap();
        let reply = db
            .post_message(channel, Some(root), "Reply about roadmap")
            .unwrap();
        let unrelated = db.post_message(channel, None, "Channel roadmap").unwrap();
        let outside = db.post_message(other, None, "Design roadmap").unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1100.0, 780.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        rt.on_key = Some(State::window_shortcut);
        let press = |rt: &mut Runtime<State>, key: &str| {
            for _ in 0..18 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        let key = |rt: &mut Runtime<State>, key: rune::Key, mods: rune::Mods| {
            rt.key(rune::KeyEvent { key, mods });
            rt.frame(1.0 / 60.0);
        };
        let command = |rt: &mut Runtime<State>, ch| {
            key(
                rt,
                rune::Key::Command(ch),
                rune::Mods {
                    cmd: true,
                    ctrl: !cfg!(target_os = "macos"),
                    logo: cfg!(target_os = "macos"),
                    ..rune::Mods::default()
                },
            );
        };
        let submit = |rt: &mut Runtime<State>| {
            rt.ime(rune::Ime::Commit("roadmap".into()));
            key(rt, rune::Key::Enter, rune::Mods::default());
        };

        press(&mut rt, &format!("thread-{root}"));
        press(&mut rt, &format!("reply-{root}"));
        command(&mut rt, 'k');
        assert_eq!(
            rt.state.drafts[&(channel, Some(root))].text,
            "[link text](https://)"
        );
        assert!(rt.state.search.is_none());
        command(&mut rt, 'f');
        assert_eq!(rt.state.search.as_ref().unwrap().thread, Some(root));
        submit(&mut rt);
        assert!(rt.find(&format!("search-hit-{root}")).is_some());
        assert!(rt.find(&format!("search-hit-{reply}")).is_some());
        assert!(rt.find(&format!("search-hit-{unrelated}")).is_none());
        assert!(rt.find(&format!("search-hit-{outside}")).is_none());
        press(&mut rt, &format!("search-hit-{root}"));
        assert_eq!(rt.state.thread, Some(root));
        assert!(rt.state.search.is_none());

        press(&mut rt, &format!("message-{channel}"));
        command(&mut rt, 'f');
        assert_eq!(rt.state.search.as_ref().unwrap().channel, Some(channel));
        assert!(rt.state.search.as_ref().unwrap().thread.is_none());
        submit(&mut rt);
        assert!(rt.find(&format!("search-hit-{unrelated}")).is_some());
        assert!(rt.find(&format!("search-hit-{outside}")).is_none());
        command(&mut rt, 'k');
        assert!(rt.state.search.as_ref().unwrap().channel.is_none());
        submit(&mut rt);
        assert!(rt.find(&format!("search-hit-{outside}")).is_some());
        command(&mut rt, 'k');
        assert_eq!(rt.state.search.as_ref().unwrap().query.text, "roadmap");
        key(&mut rt, rune::Key::Escape, rune::Mods::default());
        assert!(rt.state.search.is_none());

        command(&mut rt, '\\');
        assert!(rt.state.sidebar_collapsed);
        assert!(rt.find("show-inbox").is_none());
        assert!(rt.find("toggle-sidebar").is_some());
        command(&mut rt, '/');
        assert!(rt.find("close-shortcuts").is_some());
        key(&mut rt, rune::Key::Escape, rune::Mods::default());
        assert!(rt.find("close-shortcuts").is_none());
        press(&mut rt, "toggle-sidebar");
        assert!(rt.find("show-inbox").is_some());
        command(&mut rt, ',');
        assert!(rt.find("profile-display-name").is_some());
    }

    #[test]
    fn message_search_combines_sender_channel_and_sort_filters() {
        let db = Workspace::open(":memory:").unwrap();
        let general = db.channels().unwrap()[0].id;
        let design = db.create_channel("Design").unwrap();
        let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
        db.join_public_channel(design, reviewer).unwrap();
        let earlier = db
            .post_message_as(design, None, "Report report report report", reviewer)
            .unwrap();
        db.post_message_as(general, None, "Report from the agent", reviewer)
            .unwrap();
        let latest = db
            .post_message_as(
                design,
                None,
                "Report with lots of unrelated words around this short phrase",
                reviewer,
            )
            .unwrap();
        db.post_message(design, None, "Report from the local user")
            .unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1000.0, 700.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let click = |rt: &mut Runtime<State>, key: &str| {
            rt.frame(0.0);
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        click(&mut rt, "show-workspace-search");
        rt.update(|s, _| s.search.as_mut().unwrap().query.replace_text("Report"));
        click(&mut rt, "pick-search-sender");
        click(&mut rt, &format!("search-sender-{reviewer}"));
        assert_eq!(
            rt.state
                .search
                .as_ref()
                .unwrap()
                .hits
                .as_ref()
                .unwrap()
                .len(),
            3
        );
        click(&mut rt, "pick-search-channel");
        click(&mut rt, &format!("search-channel-{design}"));
        let ids = |state: &State| {
            state
                .search
                .as_ref()
                .unwrap()
                .hits
                .as_ref()
                .unwrap()
                .iter()
                .map(|hit| hit.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&rt.state), [earlier, latest]);
        click(&mut rt, "search-sort-recent");
        assert_eq!(ids(&rt.state), [latest, earlier]);
        click(&mut rt, "pick-search-dates");
        click(&mut rt, "search-date-after");
        rt.ime(Ime::Commit("9998-01-01".into()));
        click(&mut rt, "apply-search-dates");
        assert!(ids(&rt.state).is_empty());
        click(&mut rt, "pick-search-dates");
        rt.update(|s, _| s.search.as_mut().unwrap().before.replace_text("2026-02-30"));
        click(&mut rt, "apply-search-dates");
        assert!(rt.state.error.as_deref().unwrap().contains("Before"));
        assert!(ids(&rt.state).is_empty());
        click(&mut rt, "clear-search-dates");
        assert_eq!(ids(&rt.state), [latest, earlier]);
        click(&mut rt, &format!("search-hit-{latest}"));
        assert_eq!(rt.state.active, design);
        assert!(rt.state.search.is_none());
    }

    #[test]
    fn task_and_message_links_keep_cross_channel_targets_and_read_positions() {
        let db = Workspace::open(":memory:").unwrap();
        let general = db.channels().unwrap()[0].id;
        let design = db.create_channel("Design team").unwrap();
        let local_task = db.create_task(general, "Local task").unwrap();
        let task = db.create_task(design, "Design task").unwrap();
        let root = db.post_message(design, None, "Design discussion").unwrap();
        let peer = db.register_agent("reviewer", "Reviewer").unwrap();
        db.join_public_channel(design, peer).unwrap();
        db.set_thread_followed(db.local_member().unwrap().id, design, root, true)
            .unwrap();
        let reply = db
            .post_message_as(design, Some(root), "Look here", peer)
            .unwrap();
        let unread = db
            .post_message_as(design, None, "A different unread post", peer)
            .unwrap();
        let source =
            format!("See task #{local_task}, #Design team:#{task}, and #Design team msg={reply}.");
        let post = db.post_message(general, None, &source).unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1000.0, 700.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let clipboard = rune::clipboard::memory();
        rt.use_clipboard(&clipboard);
        let click = |rt: &mut Runtime<State>, key: &str| {
            rt.frame(0.0);
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        click(&mut rt, &format!("copy-message-reference-true-{post}"));
        assert_eq!(
            clipboard.text().unwrap().as_str(),
            references::workspace_message_link(&rt.state.workspace_identity, general, post)
        );
        click(&mut rt, &format!("raft-local:task/{general}/{local_task}"));
        assert_eq!(rt.state.task_status_panel.as_ref().unwrap().id, local_task);
        click(&mut rt, &format!("raft-local:task/{design}/{task}"));
        let panel = rt.state.task_status_panel.as_ref().unwrap();
        assert_eq!((panel.channel, panel.id), (design, task));
        click(&mut rt, &format!("copy-task-reference-{task}"));
        assert_eq!(
            clipboard.text().unwrap().as_str(),
            references::workspace_task_link(&rt.state.workspace_identity, design, task)
        );
        assert_eq!(
            rt.state
                .unread
                .iter()
                .filter(|entry| entry.channel_id == design)
                .count(),
            2
        );

        click(&mut rt, &format!("channel-{general}"));
        click(&mut rt, &format!("raft-local:message/{design}/{reply}"));
        assert_eq!(rt.state.thread, Some(root));
        assert!(rt.find(&format!("post-false-{reply}")).is_some());
        assert!(
            rt.state
                .unread
                .iter()
                .any(|entry| entry.channel_id == design
                    && entry.parent_id.is_none()
                    && entry.count == 1)
        );
        assert!(
            rt.state
                .db
                .messages(design, None)
                .unwrap()
                .iter()
                .any(|post| post.id == unread)
        );
        assert!(
            !rt.state
                .unread
                .iter()
                .any(|entry| entry.parent_id == Some(root))
        );
        assert!(rt.take_url_requests().is_empty());
        assert_eq!(
            rt.state
                .db
                .messages(general, None)
                .unwrap()
                .last()
                .unwrap()
                .body,
            source
        );
    }

    #[test]
    fn workspace_references_open_channels_threads_and_agent_conversations() {
        let db = Workspace::open(":memory:").unwrap();
        let general = db.channels().unwrap()[0].id;
        let design = db.create_channel("Design team").unwrap();
        let reviewer = db.register_agent("reviewer_qa", "Reviewer").unwrap();
        let root = db.post_message(design, None, "Design decisions").unwrap();
        let source = format!(
            "See #Design team or #Design team:{root}, and ask **@reviewer_qa**.\n\n`#Design team` and `@reviewer_qa`\n\nhttps://example.test/#Design\n\n> #Design team\n\n[Documentation](https://example.test/notes)"
        );
        db.post_message(general, None, &source).unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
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
        let channel_link = format!("raft-local:channel/{design}");
        let thread_link = format!("{channel_link}/{root}");
        let agent_link = format!("raft-local:agent/{reviewer}");
        let linked = references::linkify(&source, general, &rt.state.agents, &rt.state.channels);
        assert_eq!(linked.matches("raft-local:").count(), 3);
        assert!(linked.contains("https://example.test/#Design"));
        assert!(linked.contains("`#Design team` and `@reviewer_qa`"));
        press(&mut rt, &channel_link);
        assert_eq!(rt.state.active, design);
        assert_eq!(rt.state.thread, None);
        press(&mut rt, &format!("channel-{general}"));
        press(&mut rt, &thread_link);
        assert_eq!(rt.state.thread, Some(root));
        press(&mut rt, &format!("channel-{general}"));
        press(&mut rt, &agent_link);
        assert_eq!(
            rt.state
                .channels
                .iter()
                .find(|channel| channel.id == rt.state.active)
                .unwrap()
                .reference(),
            "dm:@reviewer_qa"
        );
        assert!(rt.take_url_requests().is_empty());
        assert_eq!(rt.state.db.messages(general, None).unwrap()[0].body, source);
    }

    #[test]
    fn composer_send_preference_applies_to_posts_replies_and_tasks() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let root = db.post_message(channel, None, "Parent message").unwrap();
        db.register_agent("reviewer", "Reviewer").unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1200.0, 800.0),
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
        let enter = |rt: &mut Runtime<State>, ctrl, shift| {
            rt.key(rune::KeyEvent {
                key: rune::Key::Enter,
                mods: rune::Mods {
                    ctrl,
                    shift,
                    ..Default::default()
                },
            });
            rt.frame(1.0 / 60.0);
        };
        assert!(!rt.state.send_with_modifier);
        press(&mut rt, "show-profile");
        press(&mut rt, "send-key-modifier");
        assert!(rt.state.db.send_with_modifier().unwrap());
        rt.state.refresh_workspace_views().unwrap();
        assert!(rt.state.send_with_modifier);
        press(&mut rt, "cancel-profile");

        press(&mut rt, &format!("message-{channel}"));
        rt.ime(Ime::Commit("@rev".into()));
        enter(&mut rt, false, false);
        assert_eq!(rt.state.db.drafts().unwrap()[0].body, "@reviewer ");
        enter(&mut rt, false, false);
        rt.ime(Ime::Commit("Second line".into()));
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.db.drafts().unwrap()[0].body,
            "@reviewer \nSecond line"
        );
        assert_eq!(rt.state.messages.len(), 1);
        rt.ime(Ime::Preedit("に".into(), None, Vec::new()));
        enter(&mut rt, true, false);
        assert_eq!(rt.state.messages.len(), 1);
        rt.ime(Ime::Commit("日".into()));
        enter(&mut rt, true, false);
        assert_eq!(
            rt.state.messages.last().unwrap().body,
            "@reviewer \nSecond line日"
        );

        press(&mut rt, &format!("thread-{root}"));
        press(&mut rt, &format!("reply-{root}"));
        rt.ime(Ime::Commit("Thread reply".into()));
        enter(&mut rt, true, true);
        rt.ime(Ime::Commit("Details".into()));
        assert!(rt.state.replies.is_empty());
        enter(&mut rt, true, false);
        assert_eq!(
            rt.state.replies.last().unwrap().body,
            "Thread reply\nDetails"
        );

        press(&mut rt, &format!("message-{channel}"));
        rt.ime(Ime::Commit("Deliver the draft".into()));
        enter(&mut rt, true, true);
        assert_eq!(
            rt.state.db.tasks(channel).unwrap()[0].title,
            "Deliver the draft"
        );

        press(&mut rt, "show-profile");
        press(&mut rt, "send-key-enter");
        assert!(!rt.state.db.send_with_modifier().unwrap());
        press(&mut rt, "cancel-profile");
        press(&mut rt, &format!("message-{channel}"));
        rt.ime(Ime::Commit("First line".into()));
        enter(&mut rt, false, true);
        rt.ime(Ime::Commit("Second line".into()));
        enter(&mut rt, false, false);
        assert_eq!(
            rt.state.messages.last().unwrap().body,
            "First line\nSecond line"
        );
    }

    #[test]
    fn composer_suggests_channels_and_tasks_without_submitting_the_draft() {
        let db = Workspace::open(":memory:").unwrap();
        let general = db.channels().unwrap()[0].id;
        let design = db.create_channel("Design team").unwrap();
        let task = db.create_task(general, "Review the release").unwrap();
        let other_task = db.create_task(design, "Review another release").unwrap();
        let agent = db.register_agent("reviewer", "Reviewer").unwrap();
        let direct = db.open_direct_conversation(agent).unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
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
        let type_text = |rt: &mut Runtime<State>, text: &str| {
            rt.ime(Ime::Commit(text.into()));
            rt.frame(1.0 / 60.0);
        };
        let key = |rt: &mut Runtime<State>, key| {
            rt.key(rune::KeyEvent {
                key,
                mods: Default::default(),
            });
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, &format!("message-{general}"));
        type_text(&mut rt, "#");
        assert!(rt.find(&format!("suggest-channel-{design}")).is_some());
        assert!(rt.find(&format!("suggest-channel-{direct}")).is_none());
        type_text(&mut rt, "des");
        key(&mut rt, rune::Key::Enter);
        assert_eq!(rt.state.db.drafts().unwrap()[0].body, "#Design team ");
        assert_eq!(rt.state.messages.len(), 1);

        type_text(&mut rt, "and task #review");
        assert!(rt.find(&format!("suggest-task-{task}")).is_some());
        assert!(rt.find(&format!("suggest-task-{other_task}")).is_none());
        press(&mut rt, &format!("suggest-task-{task}"));
        assert_eq!(
            rt.state.db.drafts().unwrap()[0].body,
            format!("#Design team and task #{task} ")
        );
        key(&mut rt, rune::Key::Enter);
        assert!(rt.find(&format!("raft-local:channel/{design}")).is_some());
        assert!(
            rt.find(&format!("raft-local:task/{general}/{task}"))
                .is_some()
        );

        press(&mut rt, &format!("message-{general}"));
        type_text(&mut rt, "> #des");
        assert!(rt.find("composer-reference-suggestions").is_none());
    }

    #[test]
    fn reference_suggestions_insert_handles_and_respect_the_active_conversation() {
        let db = Workspace::open(":memory:").unwrap();
        let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
        let qa = db
            .register_agent("reviewer-qa", "Quality reviewer")
            .unwrap();
        db.save_agent_runtime(
            qa,
            &RuntimeConfig {
                wake_on_mention: true,
                ..RuntimeConfig::default()
            },
        )
        .unwrap();
        let state = State::load(db).unwrap();
        let channel = state.active;
        let mut rt = Runtime::new(
            state,
            view,
            (1000.0, 700.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            rt.frame(0.0);
            let (x, y) = rt.find(key).unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        let type_text = |rt: &mut Runtime<State>, text: &str| {
            rt.ime(Ime::Commit(text.into()));
            rt.frame(1.0 / 60.0);
        };
        let key = |rt: &mut Runtime<State>, key| {
            rt.key(rune::KeyEvent {
                key,
                mods: Default::default(),
            });
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, &format!("message-{channel}"));
        type_text(&mut rt, "Please @rev");
        assert!(rt.find(&format!("mention-agent-{reviewer}")).is_some());
        assert!(rt.find(&format!("mention-agent-{qa}")).is_some());
        key(&mut rt, rune::Key::Down);
        key(&mut rt, rune::Key::Tab);
        assert_eq!(
            rt.state.db.drafts().unwrap()[0].body,
            "Please @reviewer-qa "
        );
        assert!(rt.state.messages.is_empty());
        type_text(&mut rt, "review this");
        key(&mut rt, rune::Key::Enter);
        assert_eq!(rt.state.messages[0].body, "Please @reviewer-qa review this");
        let wakes = rt.state.db.pending_agent_wakes(Some(qa)).unwrap();
        assert_eq!(wakes[0].message, Some(rt.state.messages[0].id));
        assert_eq!(wakes[0].kind, "mention");

        let root = rt.state.messages[0].id;
        press(&mut rt, &format!("edit-true-{root}"));
        rt.update(|s, _| {
            let edit = &mut s.message_edit.as_mut().unwrap().draft;
            edit.replace_text("@quality, see below");
            edit.set_caret("@quality".len());
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find(&format!("mention-agent-{qa}")).is_some());
        press(&mut rt, &format!("mention-agent-{qa}"));
        let edit = &rt.state.message_edit.as_ref().unwrap().draft;
        assert_eq!(edit.text, "@reviewer-qa, see below");
        assert!(rt.find("composer-reference-suggestions").is_none());
        press(&mut rt, "cancel-message-edit");
        press(&mut rt, &format!("thread-{root}"));
        press(&mut rt, &format!("reply-{root}"));
        type_text(&mut rt, "@quality");
        press(&mut rt, &format!("mention-agent-{qa}"));
        assert_eq!(
            rt.state.drafts[&(channel, Some(root))].text,
            "@reviewer-qa "
        );

        rt.update(|s, _| s.open_agent_conversation(reviewer));
        let direct = rt.state.active;
        press(&mut rt, &format!("message-{direct}"));
        type_text(&mut rt, "@");
        assert!(rt.find(&format!("mention-agent-{reviewer}")).is_some());
        assert!(rt.find(&format!("mention-agent-{qa}")).is_none());
        key(&mut rt, rune::Key::Escape);
        assert!(rt.find("composer-reference-suggestions").is_none());
    }

    #[test]
    fn desktop_task_delete_requires_confirming_the_current_revision() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let task = db.create_task(channel, "Delete this task").unwrap();
        let source = db.tasks(channel).unwrap()[0].source_message_id.unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1100.0, 780.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        rt.update(|s, tx| s.open_task_in_channel(channel, task, tx));
        let press = |rt: &mut Runtime<State>, key: &str| {
            rt.frame(0.0);
            rt.update(|_, tx| tx.scroll_into_view(key));
            rt.frame(1.0 / 60.0);
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, "delete-task");
        press(&mut rt, "cancel-task-delete");
        assert!(rt.state.db.task_exists(channel, task).unwrap());
        press(&mut rt, "delete-task");
        rt.state
            .db
            .set_task_status(channel, task, "in_progress", None)
            .unwrap();
        press(&mut rt, "confirm-task-delete");
        assert!(rt.state.db.task_exists(channel, task).unwrap());
        assert!(rt.state.error.as_deref().unwrap().contains("task changed"));
        press(&mut rt, "delete-task");
        press(&mut rt, "confirm-task-delete");
        assert!(rt.state.task_status_panel.is_none());
        assert!(!rt.state.db.task_exists(channel, task).unwrap());
        assert!(
            rt.state
                .db
                .message_at(channel, None, source)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn history_pages_keep_old_message_links_and_their_threads_reachable() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let writer = Workspace::open(&path).unwrap();
        let channel = db.channels().unwrap()[0].id;
        let root = db.post_message(channel, None, "Old root").unwrap();
        let reply = db.post_message(channel, Some(root), "Old reply").unwrap();
        for index in 0..HISTORY_PAGE_SIZE + 4 {
            db.post_message(channel, None, &format!("Channel post {index}"))
                .unwrap();
            db.post_message(channel, Some(root), &format!("Thread reply {index}"))
                .unwrap();
        }
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1100.0, 780.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, container: &str, key: &str| {
            rt.frame(0.0);
            rt.update(|_, tx| tx.scroll_into_view_in(container, key));
            rt.frame(1.0 / 60.0);
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        let timeline = format!("timeline-{channel}");
        assert_eq!(rt.state.messages.len(), HISTORY_PAGE_SIZE);
        let first_recent = rt.state.messages[0].id;
        assert!(first_recent > root);
        press(&mut rt, &timeline, "channel-history-older");
        assert_eq!(rt.state.messages[0].id, root);
        assert!(rt.state.messages.last().unwrap().id < first_recent);
        assert!(rt.state.channel_history.has_newer);
        press(&mut rt, &timeline, "channel-history-newer");
        assert_eq!(rt.state.messages[0].id, first_recent);

        let link = format!("{}message/{channel}/{reply}", references::PREFIX);
        rt.update(|s, tx| s.open_message_link(&link, tx));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.error.is_none(), "{:?}", rt.state.error);
        assert_eq!(rt.state.thread_root.as_ref().unwrap().id, root);
        assert!(rt.state.messages.iter().all(|message| message.id != root));
        assert_eq!(rt.state.replies.last().unwrap().id, reply);
        assert!(rt.find(&format!("post-false-{reply}")).is_some());
        let new = writer
            .post_message(channel, Some(root), "New reply after opening history")
            .unwrap();
        rt.update(|s, _| assert!(s.refresh_from_external_commit().unwrap()));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.replies.last().unwrap().id, reply);
        press(&mut rt, &format!("replies-{root}"), "thread-history-latest");
        assert_eq!(rt.state.replies.len(), HISTORY_PAGE_SIZE);
        assert_eq!(rt.state.replies.last().unwrap().id, new);
    }

    #[test]
    fn thread_timeline_refreshes_and_jumps_to_a_human_reply_outside_loaded_history() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let writer = Workspace::open(&path).unwrap();
        let channel = db.channels().unwrap()[0].id;
        let agent = db.register_agent("worker", "Worker").unwrap();
        let root = db
            .post_message_as(channel, None, "Agent starter", agent)
            .unwrap();
        let reply = db
            .post_message(channel, Some(root), "**Original** request")
            .unwrap();
        let agent_reply = db
            .post_message_as(channel, Some(root), "Agent reply", agent)
            .unwrap();
        for _ in 0..HISTORY_PAGE_SIZE {
            db.post_message_as(channel, Some(root), "Agent update", agent)
                .unwrap();
        }
        db.post_message(channel, Some(root), "Human update")
            .unwrap();
        db.post_message(channel, Some(root), "Human feedback")
            .unwrap();

        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1200.0, 900.0),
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
        press(&mut rt, &format!("thread-{root}"));
        assert!(rt.state.error.is_none(), "{:?}", rt.state.error);
        assert!(!rt.state.replies.iter().any(|message| message.id == reply));
        assert!(rt.find("toggle-thread-outline").is_none());

        let fourth = writer
            .post_message(channel, Some(root), "Fourth human reply")
            .unwrap();
        rt.update(|s, _| assert!(s.refresh_from_external_commit().unwrap()));
        press(&mut rt, "toggle-thread-outline");
        assert!(rt.state.error.is_none(), "{:?}", rt.state.error);
        assert!(rt.find(&format!("thread-outline-entry-{root}")).is_some());
        assert!(
            rt.find(&format!("thread-outline-entry-{agent_reply}"))
                .is_none()
        );
        assert!(rt.find(&format!("thread-outline-entry-{fourth}")).is_some());
        assert_eq!(
            rt.state
                .db
                .thread_outline(
                    rt.state.local_member.id,
                    channel,
                    root,
                    workspace::ThreadOutlineSlice::Latest
                )
                .unwrap()
                .items[0]
                .preview,
            "Original request"
        );

        for _ in 0..18 {
            rt.frame(1.0 / 60.0);
        }
        press(&mut rt, &format!("thread-outline-entry-{reply}"));
        assert!(rt.state.error.is_none(), "{:?}", rt.state.error);
        assert_eq!(rt.state.thread, Some(root));
        assert_eq!(rt.state.replies.last().unwrap().id, reply);
        assert!(rt.state.thread_history.has_newer);
        assert!(rt.find("thread-outline").is_none());

        press(&mut rt, "toggle-thread-outline");
        for _ in 0..18 {
            rt.frame(1.0 / 60.0);
        }
        press(&mut rt, &format!("thread-outline-entry-{root}"));
        assert_eq!(rt.state.thread, Some(root));
        assert!(rt.find("thread-outline").is_none());
        writer.delete_message(channel, fourth).unwrap();
        rt.update(|s, _| assert!(s.refresh_from_external_commit().unwrap()));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("toggle-thread-outline").is_none());
    }

    #[test]
    fn mark_unread_from_a_message_reopens_the_right_scope_and_clears_the_marker() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let me = db.local_member().unwrap().id;
        let agent = db.register_agent("reviewer", "Reviewer").unwrap();
        let first = db.post_message_as(channel, None, "Earlier", agent).unwrap();
        let next = db
            .post_message_as(channel, None, "Return here", agent)
            .unwrap();
        let last = db
            .post_message_as(channel, None, "Read later", agent)
            .unwrap();
        db.mark_read(me, channel, None, last).unwrap();
        let reply = db
            .post_message_as(channel, Some(first), "Thread return point", agent)
            .unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1100.0, 780.0),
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
        press(&mut rt, &format!("mark-message-unread-true-{next}"));
        assert_eq!(rt.state.unread[0].count, 2);
        assert_eq!(rt.state.unread[0].first_activity, Some(next));
        assert!(rt.state.unread[0].manually_unread);
        press(&mut rt, "show-inbox");
        press(&mut rt, &format!("unread-{channel}-0"));
        assert!(rt.state.unread.is_empty());
        assert!(rt.find(&format!("post-true-{next}")).is_some());

        press(&mut rt, &format!("thread-{first}"));
        press(&mut rt, &format!("mark-message-unread-false-{reply}"));
        assert_eq!(rt.state.unread[0].parent_id, Some(first));
        assert_eq!(rt.state.unread[0].first_activity, Some(reply));
        assert!(rt.state.followed_threads.is_empty());
        press(&mut rt, "show-inbox");
        press(&mut rt, &format!("unread-{channel}-{first}"));
        assert_eq!(rt.state.thread, Some(first));
        assert!(rt.state.unread.is_empty());
    }

    #[test]
    fn inbox_done_leaves_activity_that_arrived_after_the_row_was_shown() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let me = db.local_member().unwrap().id;
        let agent = db.register_agent("reviewer", "Reviewer").unwrap();
        let root = db
            .post_message_as(channel, None, "Review thread", agent)
            .unwrap();
        db.set_thread_followed(me, channel, root, true).unwrap();
        db.post_message_as(channel, Some(root), "First reply", agent)
            .unwrap();
        let task = db.create_task(channel, "Review task").unwrap();
        db.post_task_comment_as(channel, task, "First comment", agent)
            .unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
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
        press(&mut rt, "show-inbox");
        rt.state
            .db
            .post_message_as(channel, None, "Newer channel post", agent)
            .unwrap();
        press(&mut rt, &format!("unread-{channel}-0-done"));
        let unread = rt.state.db.unread_conversations(me).unwrap();
        assert_eq!(
            unread
                .iter()
                .find(|entry| entry.parent_id.is_none())
                .unwrap()
                .count,
            1
        );
        assert!(rt.state.showing_inbox);
        press(&mut rt, &format!("unread-{channel}-0-done"));
        assert!(rt.find(&format!("unread-{channel}-0")).is_none());

        rt.state
            .db
            .post_message_as(channel, Some(root), "Newer reply", agent)
            .unwrap();
        press(&mut rt, &format!("unread-{channel}-{root}-done"));
        assert_eq!(rt.state.db.unread_conversations(me).unwrap()[0].count, 1);
        assert_eq!(rt.state.followed_threads[0].root_id, root);
        press(&mut rt, &format!("unread-{channel}-{root}-done"));
        assert!(rt.find(&format!("unread-{channel}-{root}")).is_none());

        rt.state
            .db
            .post_task_comment_as(channel, task, "Newer comment", agent)
            .unwrap();
        press(&mut rt, &format!("inbox-task-{task}-done"));
        assert_eq!(rt.state.db.followed_tasks(me).unwrap()[0].unread, 1);
        press(&mut rt, &format!("inbox-task-{task}-done"));
        assert!(rt.find(&format!("inbox-task-{task}")).is_none());
        assert_eq!(rt.state.followed_tasks[0].unread, 0);
        assert!(rt.state.showing_inbox);
    }

    #[test]
    fn activity_mute_keeps_channel_catch_up_and_followed_replies() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let me = db.local_member().unwrap().id;
        let agent = db.register_agent("reviewer", "Reviewer").unwrap();
        let root = db
            .post_message_as(channel, None, "Before mute", agent)
            .unwrap();
        db.set_thread_followed(me, channel, root, true).unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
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
        press(&mut rt, "show-channel-details");
        press(&mut rt, "mute-channel-activity");
        assert!(rt.state.db.muted_channels(me).unwrap().contains(&channel));
        rt.update(|s, _| {
            s.db.post_message_as(channel, None, "Ordinary after mute", agent)
                .unwrap();
            s.db.post_message_as(channel, None, "An example `@you` in code", agent)
                .unwrap();
            s.db.post_message_as(channel, Some(root), "Followed reply", agent)
                .unwrap();
            s.refresh_workspace_views().unwrap();
        });
        let channel_row = |rt: &Runtime<State>| {
            rt.state
                .unread
                .iter()
                .find(|entry| entry.channel_id == channel && entry.parent_id.is_none())
                .map(|entry| (entry.count, entry.activity_count, entry.has_muted_mention))
                .unwrap()
        };
        assert_eq!(channel_row(&rt), (3, 1, false));
        rt.update(|s, _| {
            s.db.mark_read(me, channel, None, root).unwrap();
            s.refresh_workspace_views().unwrap();
        });
        press(&mut rt, "show-inbox");
        let top_level = format!("unread-{channel}-0");
        assert!(rt.find(&top_level).is_none());
        assert!(rt.find(&format!("unread-{channel}-{root}")).is_some());
        let mention = rt
            .state
            .db
            .post_message_as(channel, None, "Review this, @you", agent)
            .unwrap();
        rt.update(|s, _| {
            s.refresh_workspace_views().unwrap();
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(channel_row(&rt), (3, 0, true));
        assert!(rt.find(&top_level).is_some());
        rt.update(|s, _| s.set_activity_muted(channel, false));
        assert_eq!(channel_row(&rt), (3, 3, false));
        let thread_mention = rt
            .state
            .db
            .post_message_as(channel, Some(root), "Thread for @you", agent)
            .unwrap();
        let task = rt.state.db.create_task(channel, "Review").unwrap();
        let comment = rt
            .state
            .db
            .post_task_comment_as(channel, task, "Task comment for @you", agent)
            .unwrap();
        press(&mut rt, "inbox-mentions");
        assert!(
            rt.find(&format!("inbox-message-mention-{mention}"))
                .is_some(),
            "{:?}",
            rt.state.error
        );
        press(&mut rt, &format!("inbox-message-mention-{thread_mention}"));
        assert_eq!(rt.state.thread, Some(root));
        assert!(rt.find(&format!("post-false-{thread_mention}")).is_some());
        press(&mut rt, "show-inbox");
        press(&mut rt, &format!("inbox-task-mention-{comment}"));
        assert_eq!(rt.state.task_status_panel.as_ref().unwrap().id, task);
        assert!(rt.find(&format!("task-comment-{comment}")).is_some());
        press(&mut rt, "show-inbox");
        assert_eq!(
            rt.state
                .inbox_mentions
                .iter()
                .filter(|entry| !entry.unread)
                .count(),
            2
        );
    }

    #[test]
    fn external_posts_refresh_the_open_thread_without_overwriting_the_draft() {
        let path = std::env::temp_dir().join(format!(
            "raft-live-{}-{}.sqlite3",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = Workspace::open(&path).unwrap();
        let writer = Workspace::open(&path).unwrap();
        let channel = db.channels().unwrap()[0].id;
        let root = writer.post_message(channel, None, "Thread root").unwrap();
        let mut state = State::load(db).unwrap();
        state.open_thread(root);
        assert!(state.followed_threads.is_empty());
        let mut rt = Runtime::new(
            state,
            view,
            (1000.0, 700.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        rt.poll = Some(State::poll_workspace);
        rt.frame(0.0);
        let (x, y) = rt.find("toggle-thread-follow").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.followed_threads[0].root_id, root);
        let (x, y) = rt.find(&format!("reply-{root}")).unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        rt.ime(Ime::Commit("Unfinished draft".into()));
        rt.frame(1.0 / 60.0);

        let agent = writer.register_agent("reviewer", "Reviewer").unwrap();
        let reply = writer
            .post_message_as(channel, Some(root), "External reply", agent)
            .unwrap();
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(rt.state.thread, Some(root));
        assert_eq!(rt.state.replies[0].id, reply);
        assert_eq!(rt.state.replies[0].author.id, agent);
        assert!(
            rt.state
                .unread
                .iter()
                .any(|entry| entry.channel_id == channel
                    && entry.parent_id == Some(root)
                    && entry.count == 1)
        );
        assert_eq!(rt.state.agents[0].handle, "reviewer");
        assert!(rt.find(&format!("edit-false-{reply}")).is_none());
        assert!(rt.find(&format!("delete-false-{reply}")).is_none());
        assert!(rt.find(&format!("post-false-{reply}")).is_some());
        assert_eq!(
            rt.state.drafts[&(channel, Some(root))].text,
            "Unfinished draft"
        );
        assert_eq!(
            rt.presented_focus_key(),
            Some(format!("reply-{root}").as_str())
        );

        writer
            .post_message_as(channel, None, "A separate unread post", agent)
            .unwrap();
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        let (x, y) = rt.find("show-inbox").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        let (x, y) = rt.find(&format!("unread-{channel}-{root}")).unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.thread, Some(root));
        assert!(!rt.state.showing_inbox);
        assert_eq!(rt.state.unread.len(), 1);
        assert_eq!(rt.state.unread[0].parent_id, None);

        let (x, y) = rt.find("mark-thread-unread").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.unread.len(), 2);
        for key in [
            "show-inbox".to_owned(),
            "inbox-followed".to_owned(),
            format!("followed-thread-{channel}-{root}"),
        ] {
            let (x, y) = rt.find(&key).unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(rt.state.thread, Some(root));
        assert_eq!(rt.state.unread.len(), 1);

        for key in ["mark-thread-unread", "toggle-thread-follow"] {
            let (x, y) = rt.find(key).unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.followed_threads.is_empty());
        assert_eq!(rt.state.unread.len(), 1);
        assert_eq!(rt.state.unread[0].parent_id, None);

        rt.update(|s, _| s.select(channel));
        assert!(rt.state.unread.is_empty());

        rt.update(|s, tx| {
            s.open_search(true, tx);
            s.search.as_mut().unwrap().query.replace_text("External");
            s.run_search();
            s.search.as_mut().unwrap().query.replace_text("unsubmitted");
        });
        writer.post_message(channel, None, "External post").unwrap();
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        let search = rt.state.search.as_ref().unwrap();
        assert_eq!(search.query.text, "unsubmitted");
        assert_eq!(search.hits.as_ref().unwrap().len(), 2);
        let task = writer
            .create_task_from_message(channel, root, "External task")
            .unwrap();
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.tasks.iter().any(|entry| entry.id == task));
        rt.update(|s, _| {
            s.show_workspace_tasks();
            s.load_task_history(channel, task);
            s.task_comment_drafts
                .get_mut(&task)
                .unwrap()
                .replace_text("Local comment draft");
        });
        writer
            .set_task_status(channel, task, "in_progress", None)
            .unwrap();
        let comment = writer
            .post_task_comment_as(channel, task, "External comment", agent)
            .unwrap();
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        let panel = rt.state.task_status_panel.as_ref().unwrap();
        assert_eq!(panel.history[0].status, "in_progress");
        assert_eq!(panel.comments[0].id, comment);
        assert_eq!(
            rt.state
                .followed_tasks
                .iter()
                .find(|entry| entry.task_id == task)
                .unwrap()
                .unread,
            1
        );
        assert_eq!(
            rt.state.workspace_tasks.as_ref().unwrap().tasks[0].status,
            "in_progress"
        );
        assert_eq!(
            rt.state.task_comment_drafts[&task].text,
            "Local comment draft"
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            let key = key.to_owned();
            rt.update(|_, tx| tx.scroll_into_view(key.clone()));
            for _ in 0..60 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(&key).unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, "choose-task-assignee");
        press(&mut rt, "task-assignment-reason");
        rt.ime(Ime::Commit("Check release signing".into()));
        rt.frame(1.0 / 60.0);
        assert!(
            writer
                .update_task_details(
                    channel,
                    task,
                    ("External task", ""),
                    ("External task revised", ""),
                )
                .unwrap()
        );
        press(&mut rt, &format!("assign-task-member-{agent}"));
        assert!(writer.tasks(channel).unwrap()[0].assignee.is_none());
        let edit = rt
            .state
            .task_status_panel
            .as_ref()
            .unwrap()
            .assignee_edit
            .as_ref()
            .unwrap();
        assert_eq!(edit.reason.text, "Check release signing");
        assert!(rt.find("task-assignment-error").is_some());
        press(&mut rt, &format!("assign-task-member-{agent}"));
        let assigned = writer.tasks(channel).unwrap().pop().unwrap();
        assert_eq!(assigned.assignee.as_ref().unwrap().id, agent);
        assert_eq!(
            assigned.assignment_reason.as_deref(),
            Some("Check release signing")
        );
        assert!(rt.find("task-handoff-note").is_some());
        press(&mut rt, "toggle-task-revision-history");
        press(&mut rt, "choose-task-assignee");
        press(&mut rt, "assign-task-member-0");
        assert!(writer.tasks(channel).unwrap()[0].assignee.is_none());
        let revisions = rt
            .state
            .task_status_panel
            .as_ref()
            .unwrap()
            .revisions
            .as_ref()
            .unwrap();
        assert_eq!(revisions[0].revision, assigned.revision + 1);
        assert!(revisions[0].assignee.is_none());
        assert_eq!(
            revisions[1].assignment_reason.as_deref(),
            Some("Check release signing")
        );
        assert!(
            rt.find(&format!("task-revision-{}", assigned.revision))
                .is_some()
        );
        press(&mut rt, "toggle-task-revision-history");
        press(&mut rt, "search-in-task");
        rt.update(|s, _| {
            s.task_status_panel
                .as_mut()
                .unwrap()
                .comment_search
                .as_mut()
                .unwrap()
                .query
                .replace_text("External")
        });
        press(&mut rt, "submit-task-comment-search");
        assert!(rt.find(&format!("task-search-result-{comment}")).is_some());
        rt.update(|s, _| {
            s.task_status_panel
                .as_mut()
                .unwrap()
                .comment_search
                .as_mut()
                .unwrap()
                .query
                .replace_text("unsubmitted")
        });
        let next_comment = writer
            .post_task_comment_as(channel, task, "External follow-up", agent)
            .unwrap();
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        let search = rt
            .state
            .task_status_panel
            .as_ref()
            .unwrap()
            .comment_search
            .as_ref()
            .unwrap();
        assert_eq!(search.query.text, "unsubmitted");
        assert_eq!(
            search.hits.iter().map(|hit| hit.id).collect::<Vec<_>>(),
            [next_comment, comment]
        );
        press(&mut rt, &format!("task-search-result-{next_comment}"));
        assert_eq!(
            rt.state.task_comment_drafts[&task].text,
            "Local comment draft"
        );
        press(&mut rt, "close-task-comment-search");
        press(&mut rt, "show-inbox");
        press(&mut rt, "inbox-unread");
        press(&mut rt, &format!("inbox-task-{task}"));
        assert_eq!(rt.state.task_status_panel.as_ref().unwrap().id, task);
        assert_eq!(
            rt.state
                .followed_tasks
                .iter()
                .find(|entry| entry.task_id == task)
                .unwrap()
                .unread,
            0
        );
        press(&mut rt, &format!("toggle-task-follow-{task}"));
        press(&mut rt, "show-inbox");
        press(&mut rt, "inbox-tasks");
        assert!(rt.find(&format!("inbox-task-{task}")).is_none());
        let dm = writer.open_direct_conversation(agent).unwrap();
        let message = writer
            .post_message_as(dm, None, "Hello directly", agent)
            .unwrap();
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.find("channel-section-Direct messages").is_some());
        press(&mut rt, "show-members");
        press(&mut rt, &format!("message-agent-{agent}"));
        assert_eq!(rt.state.active, dm);
        assert_eq!(rt.state.messages[0].id, message);
        drop(rt);
        drop(writer);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rune_copies_and_opens_a_direct_message_link_from_search() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let member = db.register_agent("reviewer", "Reviewer").unwrap();
        let dm = db.open_direct_conversation(member).unwrap();
        let message = db.post_message(dm, None, "Direct review").unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1150.0, 820.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let clipboard = rune::clipboard::memory();
        rt.use_clipboard(&clipboard);
        let press = |rt: &mut Runtime<State>, key: &str| {
            for _ in 0..24 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        rt.update(|s, _| s.select(dm));
        press(&mut rt, &format!("copy-message-reference-true-{message}"));
        let reference = clipboard.text().unwrap();
        assert_eq!(
            reference.as_str(),
            references::workspace_message_link(&rt.state.workspace_identity, dm, message)
        );
        rt.update(|s, _| s.select(channel));
        press(&mut rt, "show-search");
        rt.ime(Ime::Commit(reference.to_string()));
        rt.frame(1.0 / 60.0);
        press(&mut rt, "open-copied-raft-link");
        assert_eq!(rt.state.active, dm);
        assert!(rt.state.search.is_none());
        assert!(rt.find(&format!("post-true-{message}")).is_some());
        press(&mut rt, "show-search");
        rt.ime(Ime::Commit("https://external.example/contact".into()));
        rt.frame(1.0 / 60.0);
        press(&mut rt, "open-copied-raft-link");
        assert!(rt.state.search.is_some());
        assert!(
            rt.state
                .error
                .as_deref()
                .is_some_and(|message| message.contains("this workspace"))
        );
    }

    #[test]
    fn channel_files_search_opens_a_task_comment_attachment() {
        use raft_rune::artifacts::{ArtifactFileData, ArtifactPublication, ArtifactTarget};

        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let member = db.local_member().unwrap().id;
        let (artifact, _) = db
            .publish_artifact(
                member,
                ArtifactPublication {
                    target: ArtifactTarget::Create(channel),
                    title: Some("Deployment report"),
                    description: None,
                    entry: Some("report.txt"),
                    note: "",
                    label: "",
                    files: &[ArtifactFileData {
                        path: "report.txt".into(),
                        bytes: b"Published".to_vec(),
                    }],
                    delete: &[],
                },
            )
            .unwrap();
        let task = db.create_task(channel, "Release review").unwrap();
        let attachment = db
            .stage_attachment(
                channel,
                member,
                &PendingAttachment {
                    name: "CAFÉ release.txt".into(),
                    bytes: b"Review the release".to_vec(),
                },
            )
            .unwrap();
        let comment = db
            .post_task_comment_with_uploads(channel, task, "Task notes", member, &[attachment])
            .unwrap();
        db.send_with_attachments(
            channel,
            None,
            "Other document",
            &[PendingAttachment {
                name: "other.txt".into(),
                bytes: b"No match".to_vec(),
            }],
            false,
        )
        .unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1150.0, 850.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            for _ in 0..22 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, "show-channel-files");
        let artifact_key = format!("channel-files-artifact-{artifact}");
        assert!(rt.find(&artifact_key).is_some());
        press(&mut rt, "channel-file-query");
        rt.ime(Ime::Commit("café".into()));
        rt.frame(1.0 / 60.0);
        let files = &rt.state.channel_files.as_ref().unwrap().files;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].attachment.id, attachment);
        assert!(rt.find(&artifact_key).is_none());
        press(&mut rt, &format!("preview-channel-file-{attachment}"));
        assert!(
            matches!(rt.state.channel_files.as_ref().unwrap().preview.as_ref(),
            Some((_, FilePreview::Text(text))) if text == "Review the release")
        );
        press(&mut rt, &format!("show-channel-file-source-{attachment}"));
        assert!(rt.state.channel_files.is_none());
        assert_eq!(rt.state.task_status_panel.as_ref().unwrap().id, task);
        assert!(rt.find(&format!("task-comment-{comment}")).is_some());
    }

    #[test]
    fn files_panel_decodes_images_and_falls_back_for_corrupt_files() {
        let png = vec![
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207,
            192, 240, 31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66,
            96, 130,
        ];
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        db.send_with_attachments(
            channel,
            None,
            "Files",
            &[
                PendingAttachment {
                    name: "preview.png".into(),
                    bytes: png.clone(),
                },
                PendingAttachment {
                    name: "corrupt.png".into(),
                    bytes: png[..8].to_vec(),
                },
            ],
            false,
        )
        .unwrap();
        let mut state = State::load(db).unwrap();
        state.toggle_channel_files();
        let panel = state.channel_files.as_ref().unwrap();
        let valid = panel.files[0].attachment.id;
        let corrupt = panel.files[1].attachment.id;
        state.preview_channel_file(valid);
        let Some((_, FilePreview::Image(image))) = &state.channel_files.as_ref().unwrap().preview
        else {
            panic!("expected a decoded image preview");
        };
        assert_eq!(image.wait().unwrap(), [1, 1]);
        let mut rt = Runtime::new(
            state,
            view,
            (1000.0, 700.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        rt.frame(0.0);
        assert!(rt.find("channel-file-image").is_some());
        rt.update(|s, _| {
            s.preview_channel_file(corrupt);
            let Some((_, FilePreview::Image(image))) = &s.channel_files.as_ref().unwrap().preview
            else {
                panic!("expected an attempted image decode");
            };
            assert!(image.wait().is_err());
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("channel-file-image").is_none());
        assert!(
            rt.elements()
                .iter()
                .any(|el| el.text.as_deref() == Some("Preview unavailable for this file."))
        );
    }

    #[test]
    fn clicking_an_imported_permalink_opens_the_local_thread_reply() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let general = db.channels().unwrap()[0].id;
        let design = db.create_channel("Design").unwrap();
        let root = db.post_message(design, None, "Imported root").unwrap();
        let reply = db
            .post_message(design, Some(root), "Imported reply")
            .unwrap();
        let url = "https://raft.example/s/editorial/channel/design?msg=reply&thread=design%3Aroot";
        db.post_message(general, None, &format!("See the archived discussion {url}"))
            .unwrap();
        let metadata = rusqlite::Connection::open(&path).unwrap();
        metadata
            .execute(
                "INSERT INTO hosted_import_source VALUES (1, 'editorial')",
                [],
            )
            .unwrap();
        metadata
            .execute(
                "INSERT INTO hosted_import_channels VALUES ('design', ?1)",
                [design],
            )
            .unwrap();
        metadata.execute(
            "INSERT INTO hosted_import_messages(remote_id, message_id) VALUES ('root', ?1), ('reply', ?2)",
            [root, reply],
        ).unwrap();
        drop(metadata);
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1000.0, 700.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        rt.frame(0.0);
        let (x, y) = rt.find(url).unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.active, design);
        assert_eq!(rt.state.thread, Some(root));
        assert_eq!(rt.state.replies[0].id, reply);
        assert!(rt.take_url_requests().is_empty());
    }

    #[test]
    fn markdown_messages_render_native_links_and_keep_their_source() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let body = "# Release\n\n**Ready** for [review](https://example.test/notes).\n\n```rust\nlet ready = true;\n```";
        db.post_message(channel, None, body).unwrap();
        let state = State::load(db).unwrap();
        let mut rt = Runtime::new(
            state,
            view,
            (1000.0, 700.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        rt.frame(0.0);
        let rendered: Vec<_> = rt
            .elements()
            .into_iter()
            .filter(|element| element.path.contains("message-body-"))
            .filter_map(|element| element.text)
            .collect();
        assert!(rendered.iter().any(|text| text == "Release"));
        assert!(
            rendered
                .iter()
                .any(|text| text.contains("Ready for review."))
        );
        assert!(
            rendered
                .iter()
                .any(|text| text.contains("let ready = true;"))
        );
        let (x, y) = rt.find("https://example.test/notes").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.take_url_requests(), ["https://example.test/notes"]);
        assert_eq!(rt.state.db.messages(channel, None).unwrap()[0].body, body);

        let press = |rt: &mut Runtime<State>, key: &str| {
            rt.frame(0.0);
            let (x, y) = rt.find(key).unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, &format!("message-{channel}"));
        let phrase = "Café review";
        rt.ime(Ime::Commit(phrase.into()));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.drafts[&(channel, None)].text, phrase);
        rt.update(|s, _| s.draft_mut(None).set_selection(0, phrase.len()));
        assert_eq!(rt.state.drafts[&(channel, None)].selected(), phrase);
        press(&mut rt, &format!("format-message-{channel}-Bold"));
        let expected = "**Café review**";
        assert_eq!(rt.state.drafts[&(channel, None)].selected(), phrase);
        assert_eq!(rt.state.db.drafts().unwrap()[0].body, expected);
        assert_eq!(
            rt.presented_focus_key(),
            Some(format!("message-{channel}").as_str())
        );
        let command = |rt: &mut Runtime<State>, ch| {
            rt.key(rune::KeyEvent {
                key: rune::Key::Command(ch),
                mods: rune::Mods {
                    cmd: true,
                    ..Default::default()
                },
            });
            rt.frame(1.0 / 60.0);
        };
        command(&mut rt, 'i');
        assert_eq!(rt.state.db.drafts().unwrap()[0].body, "**_Café review_**");
        command(&mut rt, 'z');
        assert_eq!(rt.state.db.drafts().unwrap()[0].body, expected);
        press(&mut rt, &format!("preview-message-{channel}"));
        assert!(rt.find("preview-body-message").is_some());
        press(&mut rt, "send-message");
        assert!(rt.state.db.drafts().unwrap().is_empty());
        assert_eq!(
            rt.state
                .db
                .messages(channel, None)
                .unwrap()
                .last()
                .unwrap()
                .body,
            expected
        );
        assert!(rt.find("preview-body-message").is_none());
    }

    #[test]
    fn task_discussion_edits_and_deletes_own_comments() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let task = db.create_task(channel, "Release review").unwrap();
        let comment = db
            .post_task_comment(channel, task, "Ship tomorrow")
            .unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1280.0, 900.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            rt.update(|_, tx| tx.scroll_into_view(key.to_owned()));
            for _ in 0..60 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        rt.update(|s, tx| s.open_task_in_channel(channel, task, tx));
        rt.frame(1.0 / 60.0);
        press(&mut rt, &format!("edit-task-comment-{comment}"));
        rt.update(|s, _| {
            s.composer_field_mut(ComposerField::TaskCommentEdit(comment))
                .unwrap()
                .replace_text("Ship today");
        });
        press(&mut rt, "confirm-task-comment-change");
        let panel = rt.state.task_status_panel.as_ref().unwrap();
        assert_eq!(panel.comments[0].body, "Ship today");
        assert!(panel.comments[0].edited);
        press(&mut rt, &format!("delete-task-comment-{comment}"));
        press(&mut rt, "cancel-task-comment-change");
        assert_eq!(
            rt.state.task_status_panel.as_ref().unwrap().comments.len(),
            1
        );
        press(&mut rt, &format!("delete-task-comment-{comment}"));
        press(&mut rt, "confirm-task-comment-change");
        assert!(
            rt.state
                .task_status_panel
                .as_ref()
                .unwrap()
                .comments
                .is_empty()
        );
    }

    #[test]
    fn rich_task_comments_resume_from_sqlite_and_forward_notes_keep_the_source_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let channel = db.channels().unwrap()[0].id;
        let destination = db.create_channel("Release").unwrap();
        let task = db.create_task(channel, "Check release").unwrap();
        let source = db
            .post_message(channel, None, "Original release message")
            .unwrap();
        let mount = |db| {
            Runtime::new(
                State::load(db).unwrap(),
                view,
                (1280.0, 900.0),
                Env {
                    system_dark: false,
                    scale: 1.0,
                },
            )
        };
        let press = |rt: &mut Runtime<State>, key: &str| {
            rt.frame(0.0);
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        let open_task = |rt: &mut Runtime<State>| {
            rt.update(|s, tx| s.open_task_in_channel(channel, task, tx));
            for _ in 0..60 {
                rt.frame(1.0 / 60.0);
            }
            rt.update(|_, tx| tx.scroll_into_view("rich-text-task-comment"));
            for _ in 0..60 {
                rt.frame(1.0 / 60.0);
            }
        };

        let mut rt = mount(db);
        open_task(&mut rt);
        press(&mut rt, "rich-text-task-comment");
        press(&mut rt, "task-comment-draft");
        rt.ime(Ime::Commit("Ship it".into()));
        press(&mut rt, "format-task-comment-Block quote");
        assert_eq!(rt.state.task_comment_drafts[&task].text, "Ship it");
        assert_eq!(rt.state.db.drafts().unwrap()[0].body, "> Ship it");
        drop(rt);

        let mut rt = mount(Workspace::open(&path).unwrap());
        open_task(&mut rt);
        assert_eq!(rt.state.task_comment_drafts[&task].text, "> Ship it");
        press(&mut rt, "rich-text-task-comment");
        assert_eq!(
            rt.state.task_comment_drafts[&task].active_block(),
            rune::Block::Quote
        );
        press(&mut rt, "post-task-comment");
        assert_eq!(
            rt.state.db.task_comments(channel, task).unwrap()[0].body,
            "> Ship it"
        );
        assert!(rt.state.db.drafts().unwrap().is_empty());

        rt.update(|s, _| {
            s.task_status_panel = None;
        });
        press(&mut rt, &format!("forward-true-{source}"));
        press(&mut rt, &format!("forward-channel-{destination}"));
        press(&mut rt, "rich-text-forward-note");
        assert!(rt.state.forward.as_ref().unwrap().note.is_rich());
        press(&mut rt, "forward-note");
        rt.ime(Ime::Commit("For review".into()));
        rt.frame(1.0 / 60.0);
        rt.update(|s, _| s.forward.as_mut().unwrap().note.set_selection(0, 10));
        press(&mut rt, "format-forward-note-Bold");
        assert!(
            rt.state
                .forward
                .as_ref()
                .unwrap()
                .note
                .has_mark(&rune::Mark::Bold)
        );
        assert_eq!(
            rich_composer::markdown(&rt.state.forward.as_ref().unwrap().note)
                .unwrap()
                .as_ref(),
            "**For review**"
        );
        press(&mut rt, "send-forward");
        let forwarded = rt
            .state
            .db
            .messages(destination, None)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(forwarded.body, "**For review**\n\nOriginal release message");
        assert_eq!(
            forwarded.forwarded_snapshot.as_deref(),
            Some("Original release message")
        );
    }

    #[test]
    fn rich_composer_applies_visible_marks_and_saves_markdown_drafts_and_posts() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        db.save_draft(channel, None, "Notes for release").unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1280.0, 900.0),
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
        press(&mut rt, &format!("rich-text-message-{channel}"));
        assert!(rt.state.drafts[&(channel, None)].is_rich());
        rt.update(|s, _| s.draft_mut(None).set_selection(0, "Notes".len()));
        press(&mut rt, &format!("format-message-{channel}-Bold"));
        assert_eq!(rt.state.drafts[&(channel, None)].text, "Notes for release");
        assert!(rt.state.drafts[&(channel, None)].has_mark(&rune::Mark::Bold));
        assert_eq!(
            rt.state.db.drafts().unwrap()[0].body,
            "**Notes** for release"
        );
        rt.update(|s, _| s.draft_mut(None).set_selection(10, 17));
        press(&mut rt, &format!("format-message-{channel}-Link"));
        press(&mut rt, "composer-link-url");
        rt.ime(Ime::Commit("https://example.test/release".into()));
        press(&mut rt, "apply-composer-link");
        assert!(rt.state.composer_link.is_none());
        let markdown = "**Notes** for [release](https://example.test/release)";
        assert_eq!(rt.state.db.drafts().unwrap()[0].body, markdown);
        press(&mut rt, "send-message");
        assert_eq!(
            rt.state.db.messages(channel, None).unwrap()[0].body,
            markdown
        );
        assert!(rt.state.db.drafts().unwrap().is_empty());
    }

    #[test]
    fn rune_channel_deletion_requires_confirmation_and_returns_to_default() {
        let db = Workspace::open(":memory:").unwrap();
        let general = db.channels().unwrap()[0].id;
        let channel = db.create_channel("Briefing").unwrap();
        db.post_message(channel, None, "Briefing history").unwrap();
        db.set_channel_archived(channel, true).unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1200.0, 900.0),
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
        press(&mut rt, "show-channel-details");
        assert!(rt.find("delete-channel").is_none());
        rt.update(|s, _| s.select(channel));
        press(&mut rt, "show-channel-details");
        press(&mut rt, "delete-channel");
        press(&mut rt, "cancel-channel-delete");
        assert_eq!(rt.state.active, channel);
        assert_eq!(rt.state.messages.len(), 1);
        press(&mut rt, "delete-channel");
        press(&mut rt, "confirm-channel-delete");
        assert_eq!(rt.state.active, general);
        assert!(!rt.state.showing_channel_details);
        assert!(rt.state.channels.iter().all(|entry| entry.id != channel));
        assert!(rt.state.db.messages(channel, None).unwrap().is_empty());
    }

    #[test]
    fn rune_private_channel_controls_share_and_revoke_agent_access() {
        let db = Workspace::open(":memory:").unwrap();
        let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1200.0, 900.0),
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
        press(&mut rt, "new-channel");
        press(&mut rt, "new-channel-private");
        press(&mut rt, "channel-name");
        rt.ime(Ime::Commit("Prelaunch".into()));
        press(&mut rt, "create-channel");
        let id = rt.state.active;
        assert!(!rt.state.db.member_can_read_channel(reviewer, id).unwrap());
        press(&mut rt, "show-channel-details");
        press(&mut rt, "show-channel-members");
        press(&mut rt, &format!("add-channel-member-{reviewer}"));
        assert!(rt.state.db.member_can_read_channel(reviewer, id).unwrap());
        press(&mut rt, &format!("toggle-channel-role-{reviewer}"));
        assert!(
            rt.state
                .db
                .channel_members(reviewer, id)
                .unwrap()
                .iter()
                .any(|member| member.id == reviewer && member.admin)
        );
        press(&mut rt, &format!("remove-channel-member-{reviewer}"));
        assert!(!rt.state.db.member_can_read_channel(reviewer, id).unwrap());
        press(&mut rt, "change-channel-visibility");
        assert!(rt.state.db.member_can_read_channel(reviewer, id).unwrap());
    }

    #[test]
    fn reaction_chips_toggle_the_owner_without_removing_agent_reactions() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let message = db.post_message(channel, None, "Release notes").unwrap();
        let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
        assert!(
            db.set_reaction_as(reviewer, None, message, "❤", true)
                .unwrap()
        );
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1000.0, 700.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        for (action, count) in [("add", 2), ("remove", 1)] {
            rt.frame(0.0);
            let (x, y) = rt
                .find(&format!("{action}-reaction-true-{message}-heart"))
                .unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
            assert_eq!(rt.state.messages[0].reactions[0].members.len(), count);
        }
        assert_eq!(rt.state.messages[0].reactions[0].members[0].id, reviewer);
    }

    #[test]
    fn timeline_and_side_panel_actions_write_to_sqlite() {
        let state = State::load(Workspace::open(":memory:").unwrap()).unwrap();
        let mut rt = Runtime::new(
            state,
            view,
            (1000.0, 700.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            rt.frame(0.0);
            let (x, y) = rt.find(key).unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, "new-channel");
        press(&mut rt, "channel-name");
        rt.ime(Ime::Commit("Design".into()));
        press(&mut rt, "create-channel");
        let channel = rt.state.active;
        assert!(
            rt.state
                .channels
                .iter()
                .any(|c| c.id == channel && c.name == "Design")
        );
        press(&mut rt, &format!("message-{channel}"));
        rt.ime(Ime::Commit("An update".into()));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.db.drafts().unwrap()[0].body, "An update");
        press(&mut rt, "send-message");
        assert!(rt.state.db.drafts().unwrap().is_empty());
        let root = rt.state.messages[0].id;
        press(&mut rt, &format!("thread-{root}"));
        press(&mut rt, &format!("reply-{root}"));
        rt.ime(Ime::Commit("A reply".into()));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.db.drafts().unwrap()[0].parent_id, Some(root));
        press(&mut rt, "send-reply");
        assert!(rt.state.db.drafts().unwrap().is_empty());
        assert_eq!(rt.state.thread, Some(root));
        assert_eq!(rt.state.replies[0].body, "A reply");
        assert_eq!(rt.state.messages[0].replies, 1);

        let reply = rt.state.replies[0].id;
        press(&mut rt, &format!("react-false-{reply}"));
        press(&mut rt, &format!("choose-reaction-false-{reply}-heart"));
        assert_eq!(rt.state.replies[0].reactions[0].key, "heart");
        press(&mut rt, &format!("remove-reaction-false-{reply}-heart"));
        assert!(rt.state.replies[0].reactions.is_empty());
        press(&mut rt, &format!("bookmark-false-{reply}"));
        assert!(rt.state.replies[0].saved);
        press(&mut rt, &format!("edit-false-{reply}"));
        assert_eq!(
            rt.state.message_edit.as_ref().unwrap().draft.text,
            "A reply"
        );
        rt.state
            .message_edit
            .as_mut()
            .unwrap()
            .draft
            .replace_text("Discarded");
        press(&mut rt, "cancel-message-edit");
        assert_eq!(rt.state.replies[0].body, "A reply");
        press(&mut rt, &format!("edit-false-{reply}"));
        rt.state
            .message_edit
            .as_mut()
            .unwrap()
            .draft
            .replace_text("Revised reply");
        press(&mut rt, "save-message-edit");
        assert_eq!(rt.state.replies[0].body, "Revised reply");
        assert!(rt.state.replies[0].edited);
        assert!(
            rt.state
                .db
                .search_messages(Some(channel), "A reply")
                .unwrap()
                .is_empty()
        );

        press(&mut rt, "show-tasks");
        press(&mut rt, "task-title");
        rt.ime(Ime::Commit("Review the update".into()));
        press(&mut rt, "create-task");
        let task = rt.state.tasks[0].id;
        press(&mut rt, &format!("task-status-{task}"));
        assert_eq!(rt.state.db.tasks(channel).unwrap()[0].status, "done");
        press(&mut rt, &format!("task-status-menu-{task}"));
        press(&mut rt, "task-move-in_progress");
        assert_eq!(rt.state.tasks[0].status, "in_progress");
        press(&mut rt, "task-move-backlog");
        press(&mut rt, "cancel-backlog");
        assert_eq!(rt.state.tasks[0].status, "in_progress");
        press(&mut rt, "task-move-backlog");
        press(&mut rt, "task-backlog-reason");
        rt.ime(Ime::Commit("Waiting for feedback".into()));
        press(&mut rt, "confirm-backlog");
        assert_eq!(rt.state.tasks[0].status, "backlog");
        let history = rt.state.db.task_status_history(channel, task).unwrap();
        assert_eq!(history[0].reason.as_deref(), Some("Waiting for feedback"));
        assert_eq!(history[1].status, "in_progress");
        assert_eq!(history[2].status, "done");

        for _ in 0..30 {
            rt.state
                .db
                .post_message(channel, Some(root), "Later activity")
                .unwrap();
        }
        press(&mut rt, "show-search");
        press(&mut rt, "search-query");
        rt.ime(Ime::Commit("Revised reply".into()));
        press(&mut rt, "submit-search");
        let hits = rt.state.search.as_ref().unwrap().hits.as_ref().unwrap();
        assert_eq!(hits.len(), 1);
        let reply = hits[0].id;
        press(&mut rt, &format!("search-hit-{reply}"));
        assert!(rt.state.search.is_none());
        assert_eq!(rt.state.thread, Some(root));
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        let (_, y) = rt.find(&format!("post-false-{reply}")).unwrap();
        let [_, top, _, height] = rt.presented(&format!("replies-{root}")).unwrap().0;
        assert!(
            (top..top + height).contains(&y),
            "reply at {y} outside thread viewport"
        );

        press(&mut rt, &format!("reply-{root}"));
        rt.ime(Ime::Commit("Unfinished reply".into()));
        press(&mut rt, "show-drafts");
        assert!(rt.state.draft_list.is_some());
        let general = rt
            .state
            .channels
            .iter()
            .find(|c| c.name == "general")
            .unwrap()
            .id;
        press(&mut rt, &format!("channel-{general}"));
        press(&mut rt, "show-drafts");
        press(&mut rt, &format!("draft-{channel}-{root}"));
        assert_eq!(rt.state.active, channel);
        assert_eq!(rt.state.thread, Some(root));
        assert!(rt.state.draft_list.is_none());
        assert_eq!(
            rt.state.drafts[&(channel, Some(root))].text,
            "Unfinished reply"
        );
        press(&mut rt, &format!("delete-true-{root}"));
        press(&mut rt, "cancel-message-delete");
        assert!(!rt.state.messages[0].deleted);
        press(&mut rt, &format!("delete-true-{root}"));
        press(&mut rt, "confirm-message-delete");
        assert!(rt.state.messages[0].deleted);
        assert_eq!(rt.state.thread, Some(root));
        assert_eq!(rt.state.replies[0].body, "Revised reply");
        assert_eq!(rt.state.db.drafts().unwrap()[0].body, "Unfinished reply");
        rt.state.db.create_task(general, "Publish notes").unwrap();
        let other_task = rt.state.db.tasks(general).unwrap()[0].id;
        press(&mut rt, "show-workspace-tasks");
        assert_eq!(rt.state.workspace_tasks.as_ref().unwrap().tasks.len(), 2);
        press(&mut rt, "filter-tasks-todo");
        assert!(rt.find(&format!("workspace-task-{task}")).is_none());
        press(&mut rt, "filter-tasks-all");
        press(&mut rt, "workspace-task-query");
        rt.ime(Ime::Commit("PUBLISH".into()));
        rt.frame(1.0 / 60.0);
        assert!(rt.find(&format!("workspace-task-{task}")).is_none());
        press(&mut rt, &format!("workspace-task-status-{other_task}"));
        press(&mut rt, "task-move-closed");
        assert_eq!(rt.state.db.tasks(general).unwrap()[0].status, "closed");
        assert_eq!(rt.state.db.tasks(channel).unwrap()[0].status, "backlog");
        press(&mut rt, "tasks-layout-board");
        assert!(rt.find("task-column-closed").is_some());
        assert!(rt.find(&format!("workspace-task-{other_task}")).is_none());
        press(&mut rt, "filter-tasks-closed");
        assert_eq!(
            rt.state.workspace_tasks.as_ref().unwrap().status,
            Some("closed")
        );
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        press(&mut rt, "task-column-toggle-closed");
        assert!(
            !rt.state
                .workspace_tasks
                .as_ref()
                .unwrap()
                .collapsed_columns
                .contains("closed"),
            "column bounds: {:?}",
            rt.presented("task-column-toggle-closed").map(|v| v.0)
        );
        press(&mut rt, &format!("workspace-task-status-{other_task}"));
        press(&mut rt, "task-move-todo");
        assert_eq!(rt.state.db.tasks(general).unwrap()[0].status, "todo");
        press(&mut rt, "filter-tasks-todo");
        assert!(rt.find(&format!("workspace-task-{other_task}")).is_some());
        press(&mut rt, "filter-tasks-all");
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        let drag_to = |rt: &mut Runtime<State>, target: [f32; 2]| {
            let [x, y, _, _] = rt
                .presented(&format!("workspace-task-{other_task}"))
                .unwrap()
                .0;
            rt.pointer_down(x + 20.0, y + 14.0);
            rt.pointer_move(target[0], target[1]);
            rt.frame(1.0 / 60.0);
            rt.pointer_up(target[0], target[1]);
            rt.frame(1.0 / 60.0);
        };
        drag_to(&mut rt, [50.0, 50.0]);
        assert_eq!(rt.state.db.tasks(general).unwrap()[0].status, "todo");
        let (x, y) = rt.find("task-column-toggle-backlog").unwrap();
        drag_to(&mut rt, [x, y]);
        assert_eq!(rt.state.db.tasks(general).unwrap()[0].status, "todo");
        press(&mut rt, "cancel-backlog");
        let (x, y) = rt.find("task-column-toggle-in_progress").unwrap();
        drag_to(&mut rt, [x, y]);
        assert_eq!(rt.state.db.tasks(general).unwrap()[0].status, "in_progress");
        press(&mut rt, "tasks-layout-list");
        press(&mut rt, &format!("workspace-task-channel-{other_task}"));
        assert_eq!(rt.state.active, general);
        assert!(rt.state.showing_tasks);

        press(&mut rt, "show-workspace-tasks");
        press(&mut rt, "workspace-new-task");
        press(&mut rt, &format!("new-task-channel-{channel}"));
        press(&mut rt, "workspace-new-task-title");
        rt.ime(Ime::Commit("Plan the release".into()));
        press(&mut rt, "workspace-save-new-task");
        let created = &rt.state.workspace_tasks.as_ref().unwrap().tasks[0];
        assert_eq!(created.title, "Plan the release");
        assert_eq!(created.channel_id, channel);
        let source = created.source_message_id.unwrap();
        assert_eq!(
            rt.state
                .db
                .search_messages(Some(channel), "Plan the release")
                .unwrap()[0]
                .id,
            source
        );
        let id = created.id;
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        press(&mut rt, &format!("workspace-task-source-{id}"));
        assert_eq!(rt.state.active, channel);
        assert!(rt.find(&format!("post-true-{source}")).is_some());
        press(&mut rt, "show-channel-details");
        press(&mut rt, "edit-channel-details");
        rt.state
            .channel_edits
            .get_mut(&channel)
            .unwrap()
            .name
            .replace_text("Release planning");
        press(&mut rt, "edit-channel-description");
        rt.ime(Ime::Commit("Plan upcoming releases".into()));
        press(&mut rt, "save-channel-details");
        let renamed = rt
            .state
            .db
            .channels()
            .unwrap()
            .into_iter()
            .find(|c| c.id == channel)
            .unwrap();
        assert_eq!(renamed.name, "Release planning");
        assert_eq!(renamed.description, "Plan upcoming releases");
        assert!(rt.state.messages.iter().any(|m| m.id == source));
        press(&mut rt, "pin-channel");
        assert!(
            rt.state
                .channels
                .iter()
                .any(|place| place.id == channel && place.pinned)
        );
        assert!(rt.find("channel-section-Pinned").is_some());
        press(&mut rt, "archive-channel");
        press(&mut rt, "cancel-channel-archive");
        assert!(!rt.state.channel_archived(channel));
        press(&mut rt, "archive-channel");
        press(&mut rt, "confirm-channel-archive");
        assert!(rt.state.channel_archived(channel));
        assert!(rt.find("channel-section-Pinned").is_none());
        assert!(rt.find("channel-section-Archived").is_some());
        assert!(rt.find("send-message").is_none());
        assert!(rt.state.db.post_message(channel, None, "Blocked").is_err());
        assert!(rt.state.db.create_task(channel, "Blocked").is_err());
        assert!(
            rt.state
                .db
                .set_task_status(channel, id, "done", None)
                .is_err()
        );
        assert_eq!(
            rt.state
                .db
                .search_messages(Some(channel), "Plan the release")
                .unwrap()[0]
                .id,
            source
        );
        assert_eq!(rt.state.db.drafts().unwrap()[0].body, "Unfinished reply");
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        press(&mut rt, &format!("channel-{general}"));
        assert_eq!(rt.state.active, general);
        press(&mut rt, "show-workspace-search");
        press(&mut rt, "search-query");
        rt.ime(Ime::Commit("Revised reply".into()));
        press(&mut rt, "search-scope-channel");
        assert!(
            rt.state
                .search
                .as_ref()
                .unwrap()
                .hits
                .as_ref()
                .unwrap()
                .is_empty()
        );
        press(&mut rt, "search-scope-workspace");
        let hits = rt.state.search.as_ref().unwrap().hits.as_ref().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].channel_id, channel);
        let hit = hits[0].id;
        press(&mut rt, &format!("search-hit-{hit}"));
        assert_eq!(rt.state.active, channel);
        assert_eq!(rt.state.thread, Some(root));
        assert!(rt.find("send-reply").is_none());
        press(&mut rt, "unarchive-channel-footer");
        assert!(!rt.state.channel_archived(channel));
        assert!(rt.find("channel-section-Pinned").is_some());
        press(&mut rt, "show-channel-details");
        press(&mut rt, "pin-channel");
        assert!(rt.find("channel-section-Pinned").is_none());
        press(&mut rt, "close-channel-details");
        assert!(rt.find("send-message").is_some());
        rt.state
            .db
            .post_message(channel, None, "Open again")
            .unwrap();
        press(&mut rt, "show-saved");
        assert_eq!(
            rt.state.saved_list.as_ref().unwrap()[0].body,
            "Revised reply"
        );
        press(&mut rt, &format!("saved-message-{reply}"));
        assert_eq!(rt.state.thread, Some(root));
        press(&mut rt, "show-saved");
        press(&mut rt, &format!("remove-saved-{reply}"));
        assert!(rt.state.saved_list.as_ref().unwrap().is_empty());

        press(&mut rt, &format!("channel-{channel}"));
        let fixture =
            std::env::temp_dir().join(format!("raft-attachment-{}.txt", std::process::id()));
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&fixture)
            .unwrap()
            .write_all(b"Attachment contents")
            .unwrap();
        let point = rt.find("composer-message").unwrap();
        rt.drop_files(vec![fixture.clone()], Some(point));
        rt.frame(1.0 / 60.0);
        std::fs::remove_file(&fixture).unwrap();
        assert_eq!(
            rt.state.pending_files[&(channel, DraftTarget::Conversation(None))].len(),
            1
        );
        press(&mut rt, "show-drafts");
        let listed = rt
            .state
            .draft_list
            .as_ref()
            .unwrap()
            .iter()
            .find(|draft| draft.channel_id == channel && draft.parent_id.is_none())
            .unwrap();
        assert!(listed.body.is_empty());
        assert_eq!(
            listed.files[0].name,
            fixture.file_name().unwrap().to_str().unwrap()
        );
        press(&mut rt, &format!("draft-{channel}-0"));
        press(&mut rt, "send-message");
        let message = rt.state.messages.last().unwrap();
        let file = &message.attachments[0];
        assert_eq!(
            rt.state.db.attachment_bytes(file.id).unwrap(),
            b"Attachment contents"
        );
        assert!(rt.find(&format!("export-true-{}", file.id)).is_some());
        let file_id = file.id;
        let message_id = message.id;
        press(&mut rt, "show-channel-files");
        assert_eq!(
            rt.state.channel_files.as_ref().unwrap().files[0]
                .attachment
                .id,
            file_id
        );
        press(&mut rt, &format!("preview-channel-file-{file_id}"));
        assert!(matches!(
            rt.state.channel_files.as_ref().unwrap().preview.as_ref(),
            Some((_, FilePreview::Text(text))) if text == "Attachment contents"
        ));
        press(&mut rt, &format!("show-channel-file-source-{file_id}"));
        assert!(rt.state.channel_files.is_none());
        assert!(rt.find(&format!("post-true-{message_id}")).is_some());
        press(&mut rt, &format!("export-true-{file_id}-artifact"));
        let artifact = rt.state.attachment_artifacts[&file_id];
        assert!(rt.find("artifact-version-1").is_some());
        assert!(rt.find("open-artifact-attachment-source").is_some());
        press(&mut rt, "open-artifact-attachment-source");
        assert!(rt.find(&format!("post-true-{message_id}")).is_some());
        press(&mut rt, &format!("export-true-{file_id}-artifact"));
        assert_eq!(rt.state.attachment_artifacts[&file_id], artifact);
        press(&mut rt, "open-artifact-attachment-source");
        rt.state.export_attachment_to(file_id, &fixture).unwrap();
        assert!(rt.state.export_attachment_to(file_id, &fixture).is_err());
        assert_eq!(std::fs::read(&fixture).unwrap(), b"Attachment contents");
        std::fs::remove_file(fixture).unwrap();
        press(&mut rt, &format!("forward-true-{message_id}"));
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        press(&mut rt, &format!("forward-channel-{general}"));
        rt.state.set_send_with_modifier(true);
        press(&mut rt, "forward-note");
        rt.ime(Ime::Commit("For the team".into()));
        rt.key(rune::KeyEvent {
            key: rune::Key::Enter,
            mods: Default::default(),
        });
        rt.ime(Ime::Commit("Please review.".into()));
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.forward.as_ref().unwrap().note.text,
            "For the team\nPlease review."
        );
        rt.key(rune::KeyEvent {
            key: rune::Key::Enter,
            mods: rune::Mods {
                ctrl: true,
                ..Default::default()
            },
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.active, general);
        let forwarded = rt.state.messages.last().unwrap();
        let forwarded_id = forwarded.id;
        let forwarded_file = forwarded.attachments[0].id;
        assert!(
            forwarded
                .body
                .starts_with("For the team\nPlease review.\n\n")
        );
        assert_eq!(
            forwarded.forwarded_from.as_ref().unwrap().message_id,
            message_id
        );
        assert_eq!(
            rt.state.db.attachment_bytes(forwarded_file).unwrap(),
            b"Attachment contents"
        );
        press(&mut rt, &format!("forward-source-true-{forwarded_id}"));
        assert_eq!(rt.state.active, channel);
        press(&mut rt, &format!("task-from-message-{message_id}"));
        assert_eq!(rt.state.task_from_message.as_ref().unwrap().0, message_id);
        rt.state
            .task_from_message
            .as_mut()
            .unwrap()
            .1
            .replace_text("Review the attachment");
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        press(&mut rt, "save-task-from-message");
        let linked = rt
            .state
            .tasks
            .iter()
            .find(|task| task.source_message_id == Some(message_id))
            .unwrap()
            .id;
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        press(&mut rt, &format!("complete-linked-task-true-{linked}"));
        assert!(
            rt.state
                .tasks
                .iter()
                .any(|task| task.id == linked && task.status == "done")
        );
        rt.state.db.delete_message(channel, message_id).unwrap();
        assert!(rt.state.db.attachment_bytes(file_id).is_err());
        assert!(rt.state.db.channel_files(channel).unwrap().is_empty());
        let snapshot = rt.state.db.messages(general, None).unwrap().pop().unwrap();
        assert!(!snapshot.forwarded_from.unwrap().available);
        assert_eq!(
            rt.state.db.attachment_bytes(forwarded_file).unwrap(),
            b"Attachment contents"
        );
        assert!(
            rt.state
                .db
                .search_messages(Some(channel), "An update")
                .unwrap()
                .is_empty()
        );
        press(&mut rt, "composer-as-task");
        assert!(rt.state.task_composers.contains(&channel));
        rt.state
            .draft_mut(None)
            .replace_text("Ship desktop build\nConfirm packaging");
        let files = rt
            .state
            .db
            .add_draft_attachments(
                channel,
                None,
                &[PendingAttachment {
                    name: "checklist.txt".into(),
                    bytes: b"Package it".to_vec(),
                }],
            )
            .unwrap();
        rt.state
            .pending_files
            .insert((channel, DraftTarget::Conversation(None)), files);
        press(&mut rt, "send-message");
        let task = rt.state.tasks.last().unwrap();
        assert_eq!(task.title, "Ship desktop build");
        assert_eq!(task.description, "Confirm packaging");
        let post = rt.state.messages.last().unwrap();
        assert_eq!(task.source_message_id, Some(post.id));
        assert_eq!(post.attachments[0].name, "checklist.txt");
        assert!(!rt.state.task_composers.contains(&channel));

        press(&mut rt, &format!("message-{channel}"));
        rt.ime(Ime::Commit("Ship via shortcut".into()));
        rt.key(rune::KeyEvent {
            key: rune::Key::Enter,
            mods: rune::Mods {
                shift: true,
                ctrl: true,
                ..rune::Mods::default()
            },
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.tasks.last().unwrap().title, "Ship via shortcut");

        press(&mut rt, "show-workspace-tasks");
        press(&mut rt, "workspace-task-query");
        rt.ime(Ime::Commit("Publish".into()));
        rt.frame(1.0 / 60.0);
        press(&mut rt, &format!("workspace-task-status-{other_task}"));
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        press(&mut rt, "edit-task-details");
        rt.state
            .task_status_panel
            .as_mut()
            .unwrap()
            .edit
            .as_mut()
            .unwrap()
            .title
            .replace_text("Discarded edit");
        press(&mut rt, "cancel-task-details");
        assert_eq!(
            rt.state.db.tasks(general).unwrap()[0].title,
            "Publish notes"
        );
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        press(&mut rt, "edit-task-details");
        let edit = rt
            .state
            .task_status_panel
            .as_mut()
            .unwrap()
            .edit
            .as_mut()
            .unwrap();
        edit.title.replace_text("Publish release notes");
        edit.description
            .replace_text("Include the desktop changes.");
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        press(&mut rt, "save-task-details");
        let task = rt.state.db.tasks(general).unwrap().remove(0);
        assert_eq!(task.title, "Publish release notes");
        assert_eq!(task.description, "Include the desktop changes.");
        let source = task.source_message_id.unwrap();
        assert_eq!(
            rt.state
                .db
                .messages(general, None)
                .unwrap()
                .iter()
                .find(|post| post.id == source)
                .unwrap()
                .body,
            "Publish notes"
        );
        press(&mut rt, &format!("channel-{channel}"));
        press(&mut rt, "new-sidebar-section");
        press(&mut rt, "sidebar-section-name");
        rt.ime(Ime::Commit("Projects".into()));
        press(&mut rt, "save-sidebar-section");
        let section = rt.state.sidebar_sections[0].id;
        assert!(rt.find(&format!("sidebar-section-{section}")).is_some());
        press(&mut rt, "show-channel-details");
        press(&mut rt, "pin-channel");
        press(&mut rt, &format!("place-channel-{section}"));
        let assigned = rt
            .state
            .channels
            .iter()
            .find(|place| place.id == channel)
            .unwrap();
        assert_eq!(assigned.sidebar_section, Some(section));
        assert!(!assigned.pinned);
        assert!(rt.find("channel-section-Pinned").is_none());
        assert!(rt.find(&format!("channel-{channel}")).is_some());
        press(&mut rt, "place-channel-0");
        assert_eq!(
            rt.state
                .channels
                .iter()
                .find(|place| place.id == channel)
                .unwrap()
                .sidebar_section,
            None
        );
        let member_id = rt.state.local_member.id;
        press(&mut rt, "show-members");
        press(&mut rt, "new-agent-profile");
        press(&mut rt, "save-agent-profile");
        assert!(rt.state.error.as_deref().unwrap().contains("handle"));
        press(&mut rt, "agent-profile-handle");
        rt.ime(Ime::Commit("reviewer".into()));
        press(&mut rt, "agent-profile-name");
        rt.ime(Ime::Commit("Reviewer".into()));
        press(&mut rt, "agent-profile-description");
        rt.ime(Ime::Commit("Reviews releases".into()));
        press(&mut rt, "save-agent-profile");
        let agent = rt.state.db.agent_member("reviewer").unwrap().id;
        assert_eq!(rt.state.agents[0].description, "Reviews releases");
        let direct = rt.state.db.open_direct_conversation(agent).unwrap();
        let post = rt
            .state
            .db
            .post_message_as(direct, None, "Existing review", agent)
            .unwrap();
        press(&mut rt, &format!("edit-agent-profile-{agent}"));
        assert!(rt.find("agent-profile-handle").is_none());
        rt.update(|s, _| {
            s.agent_profile_edit
                .as_mut()
                .unwrap()
                .name
                .replace_text("Release reviewer")
        });
        press(&mut rt, "save-agent-profile");
        let updated = rt.state.db.agent_member("reviewer").unwrap();
        assert_eq!(updated.id, agent);
        assert_eq!(
            updated.display_name,
            "Release reviewer",
            "form still open: {}, error: {:?}",
            rt.state.agent_profile_edit.is_some(),
            rt.state.error
        );
        assert_eq!(
            rt.state
                .channels
                .iter()
                .find(|c| c.id == direct)
                .unwrap()
                .label(),
            "Release reviewer"
        );
        let review = &rt.state.db.messages(direct, None).unwrap()[0];
        assert_eq!(review.id, post);
        assert_eq!(review.author.display_name, "Release reviewer");
        press(&mut rt, &format!("configure-agent-{agent}"));
        press(&mut rt, "runtime-program");
        rt.ime(Ime::Commit("worker program".into()));
        press(&mut rt, "wake-on-direct");
        press(&mut rt, "wake-on-mention");
        press(&mut rt, "wake-on-assignment");
        press(&mut rt, "wake-on-thread");
        press(&mut rt, "wake-on-task-comment");
        press(&mut rt, "wake-on-reminder");
        press(&mut rt, "save-agent-runtime");
        let config = rt.state.db.agent_runtime_config(agent).unwrap().unwrap();
        assert_eq!(config.program, "worker program");
        assert!(config.wake_on_direct);
        assert!(config.wake_on_mention);
        assert!(config.wake_on_assignment);
        assert!(config.wake_on_thread_reply);
        assert!(config.wake_on_task_comment);
        assert!(config.wake_on_reminder);
        press(&mut rt, "show-profile");
        rt.state
            .profile_edit
            .as_mut()
            .unwrap()
            .replace_text("Morgan");
        press(&mut rt, "save-profile");
        assert_eq!(rt.state.local_member.display_name, "Morgan");
        assert!(
            rt.state
                .messages
                .iter()
                .all(|post| post.author.id == member_id && post.author.display_name == "Morgan")
        );
        rt.state.draft_mut(None).replace_text("A post from Morgan");
        press(&mut rt, "send-message");
        let post = rt.state.messages.last().unwrap();
        assert_eq!(post.author.id, member_id);
        assert_eq!(post.author.display_name, "Morgan");
        press(&mut rt, "show-workspace-tasks");
        press(&mut rt, "workspace-task-query");
        rt.ime(Ime::Commit("Publish".into()));
        press(&mut rt, "tasks-scope-mine");
        assert!(rt.find("Started by you").is_some());
        press(&mut rt, &format!("workspace-task-status-{other_task}"));
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        press(&mut rt, "toggle-task-assignment");
        assert!(rt.find("Assigned to you").is_some());
        let task = rt.state.db.tasks(general).unwrap().remove(0);
        assert_eq!(task.created_by, member_id);
        assert_eq!(task.assignee.unwrap().display_name, "Morgan");
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        press(&mut rt, "task-move-done");
        assert!(rt.find(&format!("workspace-task-{other_task}")).is_none());
        press(&mut rt, "tasks-scope-all");
        assert!(rt.find(&format!("workspace-task-{other_task}")).is_some());
        press(&mut rt, &format!("workspace-task-status-{other_task}"));
        rt.update(|_, tx| tx.scroll_into_view("post-task-comment"));
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        press(&mut rt, "task-comment-draft");
        rt.state.set_send_with_modifier(true);
        let fixtures = tempfile::tempdir().unwrap();
        let input = fixtures.path().join("task-draft.txt");
        std::fs::write(&input, b"Task draft contents").unwrap();
        let point = rt.find("task-comment-draft").unwrap();
        rt.drop_files(vec![input.clone()], Some(point));
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.pending_files[&(general, DraftTarget::Task(other_task))][0].name,
            "task-draft.txt"
        );
        std::fs::remove_file(input).unwrap();
        rt.ime(Ime::Commit("**Ready** for review.".into()));
        rt.key(rune::KeyEvent {
            key: rune::Key::Enter,
            mods: Default::default(),
        });
        rt.ime(Ime::Commit("See the draft.".into()));
        rt.frame(1.0 / 60.0);
        let drafts = rt.state.db.drafts().unwrap();
        let draft = drafts
            .iter()
            .find(|draft| draft.task_id == Some(other_task))
            .unwrap();
        assert_eq!(draft.body, "**Ready** for review.\nSee the draft.");
        assert_eq!(draft.files[0].name, "task-draft.txt");
        assert!(
            rt.state
                .db
                .task_comments(general, other_task)
                .unwrap()
                .is_empty()
        );
        press(&mut rt, "show-drafts");
        press(&mut rt, &format!("draft-task-{other_task}"));
        assert_eq!(rt.state.task_status_panel.as_ref().unwrap().id, other_task);
        assert!(rt.state.draft_list.is_none());
        rt.key(rune::KeyEvent {
            key: rune::Key::Enter,
            mods: rune::Mods {
                ctrl: true,
                ..Default::default()
            },
        });
        rt.frame(1.0 / 60.0);
        let comments = rt.state.db.task_comments(general, other_task).unwrap();
        assert_eq!(comments[0].author, "Morgan");
        assert_eq!(comments[0].body, "**Ready** for review.\nSee the draft.");
        assert!(
            rt.state
                .db
                .drafts()
                .unwrap()
                .iter()
                .all(|draft| draft.task_id != Some(other_task))
        );
        assert!(
            !rt.state
                .pending_files
                .contains_key(&(general, DraftTarget::Task(other_task)))
        );
        let attachment = &comments[0].attachments[0];
        assert!(
            rt.find(&format!("export-task-attachment-{}", attachment.id))
                .is_some()
        );
        let output = fixtures.path().join("saved.txt");
        rt.state
            .export_attachment_to(attachment.id, &output)
            .unwrap();
        assert_eq!(std::fs::read(output).unwrap(), b"Task draft contents");
        assert!(
            rt.find(&format!("task-comment-{}", comments[0].id))
                .is_some()
        );
    }
}

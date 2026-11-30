use raft_rune::workspace::{
    ArchivedAgent, HumanAccount, MAX_HUMAN_ACCOUNTS, MemberDirectoryScope as Scope,
};

use super::{
    AgentIdentity, Color, El, ScrollSpec, State, TextEdit, WorkerLease, agent_profile_form,
    agent_runtime_form, button, button_face, col, desktop_theme, ink, label, line, muted, paper,
    row, selected_color, sidebar, text, text_input, type_,
};

struct HumanDraft {
    handle: TextEdit,
    name: TextEdit,
    description: TextEdit,
    admin: bool,
}

pub(super) struct MembersPage {
    query: TextEdit,
    scope: Scope,
    archived: Vec<ArchivedAgent>,
    confirm_archive: Option<i64>,
    confirm_archive_human: Option<i64>,
    human_draft: Option<HumanDraft>,
}

impl State {
    pub(super) fn show_members(&mut self) {
        if self.members_page.is_some() {
            if self.search.is_some() {
                self.close_search();
            }
            return;
        }
        let scope = self.db.member_directory_scope(self.local_member.id);
        self.clear_directory_navigation();
        self.members_page = Some(MembersPage {
            query: TextEdit::default(),
            scope: scope.as_ref().copied().unwrap_or_default(),
            archived: Vec::new(),
            confirm_archive: None,
            confirm_archive_human: None,
            human_draft: None,
        });
        self.error = scope
            .and_then(|_| self.refresh_archived_agents())
            .err()
            .map(|error| error.to_string());
    }

    pub(super) fn refresh_archived_agents(&mut self) -> rusqlite::Result<()> {
        if let Some(directory) = &mut self.members_page {
            directory.archived = self.db.archived_agents()?;
        }
        Ok(())
    }

    fn confirm_archive_agent(&mut self, member: i64) {
        self.error = self
            .archive_member_agent(member)
            .err()
            .map(|error| error.to_string());
    }

    fn archive_member_agent(&mut self, member: i64) -> Result<(), Box<dyn std::error::Error>> {
        if self.workers.contains_key(&member) {
            self.stop_agent_worker(member);
            if self.workers.contains_key(&member) {
                return Err(self
                    .error
                    .take()
                    .unwrap_or_else(|| "Could not stop the worker.".into())
                    .into());
            }
        }
        let _lease = self
            .db
            .file_path()
            .map(|path| WorkerLease::reserve(path, member))
            .transpose()?;
        self.db.archive_agent(member)?;
        if let Some(directory) = &mut self.members_page {
            directory.confirm_archive = None;
        }
        self.refresh_workspace_views()?;
        Ok(())
    }

    fn set_member_scope(&mut self, scope: Scope) {
        if let Some(directory) = &mut self.members_page {
            self.error = match self
                .db
                .set_member_directory_scope(self.local_member.id, scope)
            {
                Ok(()) => {
                    directory.scope = scope;
                    None
                }
                Err(error) => Some(error.to_string()),
            };
        }
    }

    fn open_new_human_form(&mut self) {
        if let Some(directory) = &mut self.members_page {
            directory.query.replace_text("");
            directory.confirm_archive = None;
            directory.confirm_archive_human = None;
            directory.human_draft = Some(HumanDraft {
                handle: TextEdit::default(),
                name: TextEdit::default(),
                description: TextEdit::default(),
                admin: false,
            });
            self.error = None;
        }
    }

    fn save_new_human(&mut self) {
        let Some(draft) = self
            .members_page
            .as_ref()
            .and_then(|directory| directory.human_draft.as_ref())
        else {
            return;
        };
        let handle = draft.handle.text.trim().to_owned();
        let name = draft.name.text.trim().to_owned();
        let description = draft.description.text.trim().to_owned();
        let role = if draft.admin { "admin" } else { "member" };
        match self.db.register_human(&handle, &name, &description, role) {
            Ok(_) => {
                if let Some(directory) = &mut self.members_page {
                    directory.human_draft = None;
                }
                match self.db.human_accounts() {
                    Ok(humans) => {
                        self.humans = humans;
                        self.error = None;
                    }
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn confirm_archive_human(&mut self, member: i64) {
        match self.db.archive_human(self.local_member.id, member) {
            Ok(()) => {
                if let Some(directory) = &mut self.members_page {
                    directory.confirm_archive_human = None;
                }
                match self.db.human_accounts() {
                    Ok(humans) => {
                        self.humans = humans;
                        self.error = None;
                    }
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }
}

fn matches_human(human: &HumanAccount, query: &str) -> bool {
    human.member.display_name.to_lowercase().contains(query)
        || human
            .handle
            .as_deref()
            .is_some_and(|handle| handle.contains(query.strip_prefix('@').unwrap_or(query)))
}

fn matches_agent(agent: &AgentIdentity, query: &str) -> bool {
    agent.member.display_name.to_lowercase().contains(query)
        || agent
            .handle
            .contains(query.strip_prefix('@').unwrap_or(query))
}

pub(super) fn view(s: &State, directory: &MembersPage) -> El {
    let mut filters = row().gap(4.0).role("group").label("Member type");
    for (scope, key, title) in [
        (Scope::All, "members-all", "All"),
        (Scope::Humans, "members-humans", "Humans"),
        (Scope::Agents, "members-agents", "Agents"),
    ] {
        let selected = directory.scope == scope;
        filters = filters.child(
            button_face(key, title)
                .role("radio")
                .checked(selected)
                .fill(if selected {
                    selected_color()
                } else {
                    Color::TRANSPARENT
                })
                .on_press(move |s: &mut State| s.set_member_scope(scope)),
        );
    }
    let query = directory.query.text.trim().to_lowercase();
    let mut list = col().gap(8.0);
    let mut found = false;
    if directory.scope != Scope::Agents {
        for human in s.humans.iter().filter(|human| matches_human(human, &query)) {
            found = true;
            let member = human.member.id;
            let is_active = member == s.local_member.id;
            let mut item = row()
                .key(if is_active {
                    "workspace-local-member".to_owned()
                } else {
                    format!("workspace-human-{member}")
                })
                .items_center()
                .flex_wrap()
                .gap(8.0)
                .child(label(human.member.display_name.clone(), ink()));
            if let Some(handle) = &human.handle {
                item = item.child(label(format!("@{handle}"), muted()));
            }
            item = item.child(label(
                if is_active {
                    format!("{} · Active", human.role)
                } else {
                    human.role.clone()
                },
                muted(),
            ));
            if is_active {
                item = item.child(
                    button_face("open-local-member-profile", "Edit your profile")
                        .on_press_tx(State::open_profile),
                );
            } else {
                item = item
                    .child(button(
                        format!("message-human-{member}"),
                        "Message",
                        move |s| s.open_direct_peer(member),
                    ))
                    .child(button(
                        format!("switch-human-{member}"),
                        "Switch account",
                        move |s| s.switch_human_account(member),
                    ));
                if s.local_member.id == 1 && !human.is_owner {
                    item = item.child(button(
                        format!("archive-human-{member}"),
                        "Archive",
                        move |s| {
                            if let Some(directory) = &mut s.members_page {
                                directory.confirm_archive_human = Some(member);
                            }
                        },
                    ));
                }
            }
            list = list.child(item);
            if !human.description.is_empty() {
                list = list.child(label(human.description.clone(), muted()));
            }
        }
    }
    let mut agents: Vec<_> = s
        .agents
        .iter()
        .filter(|agent| directory.scope != Scope::Humans && matches_agent(agent, &query))
        .collect();
    agents.sort_by_cached_key(|agent| agent.member.display_name.to_lowercase());
    for agent in agents {
        found = true;
        let member = agent.member.id;
        let status = s.worker_status.get(&member).map_or("Idle", String::as_str);
        let worker_action = if s.workers.contains_key(&member) {
            button(format!("stop-agent-{member}"), "Stop", move |s| {
                s.stop_agent_worker(member)
            })
        } else {
            button(format!("start-agent-{member}"), "Start", move |s| {
                s.start_agent_worker(member)
            })
        };
        list = list.child(
            row()
                .key(format!("workspace-agent-{}", agent.member.id))
                .gap(8.0)
                .items_center()
                .flex_wrap()
                .child(
                    label(agent.member.display_name.clone(), ink())
                        .min_w(0.0)
                        .truncate(),
                )
                .child(label(format!("@{}", agent.handle), muted()).truncate())
                .child(label(status, muted()).min_w(0.0).truncate().grow(1.0))
                .child(
                    button_face(format!("edit-agent-profile-{member}"), "Edit profile")
                        .on_press_tx(move |s: &mut State, tx| {
                            s.edit_agent_profile(Some(member), tx)
                        }),
                )
                .child(button(
                    format!("message-agent-{member}"),
                    "Message",
                    move |s| s.open_agent_conversation(member),
                ))
                .child(button(
                    format!("configure-agent-{member}"),
                    "Runtime",
                    move |s| s.edit_agent_runtime(member),
                ))
                .child(
                    button_face(format!("archive-agent-{member}"), "Archive").on_press_tx(
                        move |s: &mut State, tx| {
                            if let Some(directory) = &mut s.members_page {
                                directory.confirm_archive = Some(member);
                                tx.scroll_into_view("confirm-agent-archive");
                            }
                        },
                    ),
                )
                .child(worker_action),
        );
        if !agent.description.is_empty() {
            list = list.child(
                label(agent.description.clone(), muted())
                    .max_h(44.0)
                    .truncate(),
            );
        }
    }

    if directory.scope != Scope::Humans {
        let mut archived = directory
            .archived
            .iter()
            .filter(|entry| matches_agent(&entry.identity, &query))
            .peekable();
        if archived.peek().is_some() {
            found = true;
            list = list.child(label("Archived agents", muted()));
        }
        for entry in archived {
            let agent = &entry.identity;
            let member = agent.member.id;
            let mut card = col()
                .key(format!("archived-agent-{member}"))
                .gap(4.0)
                .child(label(agent.member.display_name.clone(), ink()))
                .child(label(
                    format!("@{} · Archived {}", agent.handle, entry.archived_at),
                    muted(),
                ));
            if !agent.description.is_empty() {
                card = card.child(label(agent.description.clone(), muted()));
            }
            if let Some(channel) = entry.conversation {
                card = card.child(button(
                    format!("archived-agent-history-{member}"),
                    "Open message history",
                    move |s| {
                        s.open_conversation(channel, None);
                    },
                ));
            }
            list = list.child(card);
        }
    }

    if !found {
        let empty = if query.is_empty() {
            "No agents registered."
        } else {
            "No matching members."
        };
        list = list.child(label(empty, muted()));
    }

    let mut body = col()
        .grow(1.0)
        .min_h(0.0)
        .gap(12.0)
        .scroll(ScrollSpec::default());
    if let Some(error) = &s.error {
        body = body.child(label(error.clone(), desktop_theme::danger_strong()));
    }
    if let Some(human) = s
        .humans
        .iter()
        .find(|human| directory.confirm_archive_human == Some(human.member.id))
    {
        let member = human.member.id;
        body = body.child(
            col()
                .gap(6.0)
                .child(label(
                    format!("Archive {}?", human.member.display_name),
                    ink(),
                ))
                .child(label(
                    "The account will no longer be able to sign in or post new messages.",
                    muted(),
                ))
                .child(
                    row()
                        .gap(8.0)
                        .child(button("confirm-human-archive", "Archive human", move |s| {
                            s.confirm_archive_human(member)
                        }))
                        .child(button("cancel-human-archive", "Cancel", |s| {
                            if let Some(directory) = &mut s.members_page {
                                directory.confirm_archive_human = None;
                            }
                        })),
                ),
        );
    }
    if let Some(agent) = s
        .agents
        .iter()
        .find(|agent| directory.confirm_archive == Some(agent.member.id))
    {
        let member = agent.member.id;
        body = body.child(col().gap(6.0)
            .child(label(format!("Archive {}?", agent.member.display_name), ink()))
            .child(label("The agent will stop. Its profile and message history will stay available to read.", muted()))
            .child(row().gap(8.0)
                .child(button("confirm-agent-archive", "Archive agent", move |s| s.confirm_archive_agent(member)))
                .child(button("cancel-agent-archive", "Cancel", |s| {
                    if let Some(directory) = &mut s.members_page {
                        directory.confirm_archive = None;
                    }
                }))));
    }
    let editing = s.agent_profile_edit.is_some()
        || s.runtime_edit.is_some()
        || directory.human_draft.is_some();
    if let Some(draft) = &directory.human_draft {
        let mut role_row = row().gap(4.0).role("group").label("Role");
        for (admin, key, title) in [
            (false, "human-role-member", "Member"),
            (true, "human-role-admin", "Admin"),
        ] {
            let selected = draft.admin == admin;
            role_row = role_row.child(
                button_face(key, title)
                    .role("radio")
                    .checked(selected)
                    .fill(if selected {
                        selected_color()
                    } else {
                        Color::TRANSPARENT
                    })
                    .on_press(move |s: &mut State| {
                        if let Some(draft) = s
                            .members_page
                            .as_mut()
                            .and_then(|page| page.human_draft.as_mut())
                        {
                            draft.admin = admin;
                        }
                    }),
            );
        }
        body = body.child(
            col()
                .key("new-human-form")
                .gap(8.0)
                .padding(12.0)
                .border(1.0, line())
                .radius(6.0)
                .child(text("Add human account").font(type_::LABEL).color(ink()))
                .child(label(
                    format!(
                        "{} of {MAX_HUMAN_ACCOUNTS} active human accounts used.",
                        s.humans.len()
                    ),
                    muted(),
                ))
                .child(label("Handle", ink()))
                .child(
                    text_input(&draft.handle, type_::BODY)
                        .key("human-handle")
                        .label("Handle")
                        .placeholder("alice", muted())
                        .single_line()
                        .h(36.0)
                        .px(8.0)
                        .color(ink())
                        .border(1.0, line())
                        .radius(6.0)
                        .on_edit(|s: &mut State| {
                            &mut s
                                .members_page
                                .as_mut()
                                .unwrap()
                                .human_draft
                                .as_mut()
                                .unwrap()
                                .handle
                        }),
                )
                .child(label("Display name", ink()))
                .child(
                    text_input(&draft.name, type_::BODY)
                        .key("human-name")
                        .label("Display name")
                        .placeholder("Alice Chen", muted())
                        .single_line()
                        .h(36.0)
                        .px(8.0)
                        .color(ink())
                        .border(1.0, line())
                        .radius(6.0)
                        .on_edit(|s: &mut State| {
                            &mut s
                                .members_page
                                .as_mut()
                                .unwrap()
                                .human_draft
                                .as_mut()
                                .unwrap()
                                .name
                        }),
                )
                .child(label("Description", ink()))
                .child(
                    text_input(&draft.description, type_::BODY)
                        .key("human-description")
                        .label("Description")
                        .placeholder("Optional bio or team role", muted())
                        .single_line()
                        .h(36.0)
                        .px(8.0)
                        .color(ink())
                        .border(1.0, line())
                        .radius(6.0)
                        .on_edit(|s: &mut State| {
                            &mut s
                                .members_page
                                .as_mut()
                                .unwrap()
                                .human_draft
                                .as_mut()
                                .unwrap()
                                .description
                        }),
                )
                .child(role_row)
                .child(
                    row()
                        .gap(8.0)
                        .child(
                            button("save-human", "Add human", State::save_new_human)
                                .fill(desktop_theme::attention_color()),
                        )
                        .child(button("cancel-human", "Cancel", |s| {
                            if let Some(directory) = &mut s.members_page {
                                directory.human_draft = None;
                                s.error = None;
                            }
                        })),
                ),
        );
    } else if let Some(edit) = &s.agent_profile_edit {
        body = body.child(agent_profile_form(edit));
    } else if let Some(edit) = &s.runtime_edit
        && let Some(agent) = s.agents.iter().find(|agent| agent.member.id == edit.member)
    {
        body = body.child(agent_runtime_form(edit, &agent.handle));
    }
    let mut header = row()
        .gap(8.0)
        .items_center()
        .child(text("Members").font(type_::TITLE).color(ink()).grow(1.0));
    if !editing && directory.scope != Scope::Agents && s.humans.len() < MAX_HUMAN_ACCOUNTS {
        header = header.child(
            button_face("new-human-account", "Add human")
                .border(1.0, line())
                .on_press(State::open_new_human_form),
        );
    }
    if !editing && directory.scope != Scope::Humans {
        header = header.child(
            button_face("new-agent-profile", "Register agent")
                .border(1.0, line())
                .on_press_tx(|s: &mut State, tx| {
                    s.members_page.as_mut().unwrap().query.replace_text("");
                    s.edit_agent_profile(None, tx);
                }),
        );
    }
    let mut page = col()
        .key("members-page")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .padding(24.0)
        .gap(12.0)
        .child(header);
    if !editing {
        page = page
            .child(
                text_input(&directory.query, type_::BODY)
                    .key("members-query")
                    .label("Search members")
                    .placeholder("Search members", muted())
                    .single_line()
                    .h(36.0)
                    .px(8.0)
                    .color(ink())
                    .border(1.0, line())
                    .radius(6.0)
                    .on_edit(|s: &mut State| &mut s.members_page.as_mut().unwrap().query),
            )
            .child(filters);
        body = body.child(list);
    }
    row()
        .w_full()
        .h_full()
        .fill(paper())
        .child(sidebar(s))
        .child(page.child(body))
}

#[cfg(test)]
mod tests {
    use rune::{Env, Ime, Runtime};

    use super::State;
    use crate::Workspace;

    #[test]
    fn rune_archives_an_agent_and_reopens_its_read_only_history() {
        let db = Workspace::open(":memory:").unwrap();
        let agent = db.register_agent("reviewer", "Release reviewer").unwrap();
        let dm = db.open_direct_conversation(agent).unwrap();
        db.post_message(dm, None, "Release notes").unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            crate::view,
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
        press(&mut rt, "show-members");
        press(&mut rt, &format!("archive-agent-{agent}"));
        press(&mut rt, "cancel-agent-archive");
        assert!(!rt.state.db.agent_is_archived(agent).unwrap());
        press(&mut rt, &format!("archive-agent-{agent}"));
        press(&mut rt, "confirm-agent-archive");
        assert!(rt.find(&format!("start-agent-{agent}")).is_none());
        press(&mut rt, &format!("archived-agent-history-{agent}"));
        assert_eq!(rt.state.active, dm);
        assert!(rt.find(&format!("message-{dm}")).is_none());
    }

    #[test]
    fn rune_filters_local_members_and_opens_an_agent_conversation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        db.rename_local_member("Morgan").unwrap();
        let reviewer = db
            .register_agent_with_description("reviewer", "Release reviewer", "Verifies changes")
            .unwrap();
        let planner = db.register_agent("planner", "Release planner").unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            crate::view,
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
        let reviewer_row = format!("workspace-agent-{reviewer}");
        let planner_row = format!("workspace-agent-{planner}");
        press(&mut rt, "show-members");
        assert!(rt.find("workspace-local-member").is_some());
        assert!(rt.find(&reviewer_row).is_some());
        assert!(rt.find(&planner_row).is_some());
        press(&mut rt, "members-humans");
        assert!(rt.find("workspace-local-member").is_some());
        assert!(rt.find(&reviewer_row).is_none());
        press(&mut rt, "open-local-member-profile");
        assert!(rt.find("profile-display-name").is_some());
        press(&mut rt, "show-members");
        assert!(rt.find(&reviewer_row).is_none());
        press(&mut rt, "members-agents");
        assert!(rt.find("workspace-local-member").is_none());
        press(&mut rt, "members-query");
        rt.ime(Ime::Commit("@REVIEWER".into()));
        rt.frame(1.0 / 60.0);
        assert!(rt.find(&reviewer_row).is_some());
        assert!(rt.find(&planner_row).is_none());
        press(&mut rt, &format!("message-agent-{reviewer}"));
        assert!(rt.find("members-page").is_none());
        assert_eq!(
            rt.state
                .channels
                .iter()
                .find(|channel| channel.id == rt.state.active)
                .unwrap()
                .reference(),
            "dm:@reviewer"
        );
        drop(rt);
        let db = Workspace::open(path).unwrap();
        let member = db.local_member().unwrap();
        assert_eq!(
            db.member_directory_scope(member.id).unwrap(),
            super::Scope::Agents
        );
    }

    #[test]
    fn rune_adds_human_account_messages_and_switches_active_human() {
        let db = Workspace::open(":memory:").unwrap();
        db.rename_local_member("Morgan").unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            crate::view,
            (1200.0, 820.0),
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
        press(&mut rt, "show-members");
        press(&mut rt, "new-human-account");
        press(&mut rt, "human-handle");
        rt.ime(Ime::Commit("alice".into()));
        press(&mut rt, "human-name");
        rt.ime(Ime::Commit("Alice Chen".into()));
        press(&mut rt, "human-role-admin");
        press(&mut rt, "save-human");
        assert!(rt.state.error.is_none());
        let alice = rt
            .state
            .humans
            .iter()
            .find(|h| h.handle.as_deref() == Some("alice"))
            .unwrap()
            .member
            .id;

        // Open a human-to-human DM with Alice and post a message as Morgan
        press(&mut rt, &format!("message-human-{alice}"));
        let dm = rt.state.active;
        assert_eq!(
            rt.state
                .channels
                .iter()
                .find(|c| c.id == dm)
                .unwrap()
                .reference(),
            "dm:@alice"
        );
        rt.state.draft_mut(None).replace_text("Hi Alice!");
        rt.update(|s, _| s.send(None, false));
        rt.frame(1.0 / 60.0);

        // Switch desktop session to Alice, verify unread DM from Morgan, and reply
        press(&mut rt, "show-members");
        press(&mut rt, &format!("switch-human-{alice}"));
        assert_eq!(rt.state.local_member.id, alice);
        assert!(rt.state.unread.iter().any(|u| u.channel_id == dm));
        rt.update(|s, _| s.open_conversation(dm, None));
        rt.state.draft_mut(None).replace_text("Hey Morgan!");
        rt.update(|s, _| s.send(None, false));
        let history = rt
            .state
            .db
            .read_history_as(
                alice,
                dm,
                None,
                raft_rune::workspace::HistorySlice::Latest,
                10,
            )
            .unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].author.display_name, "Morgan");
        assert_eq!(history[1].author.display_name, "Alice Chen");
    }
}

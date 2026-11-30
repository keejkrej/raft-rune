use std::collections::HashMap;

use raft_rune::{
    agent_runtime::{RuntimeSummary, WakeState},
    oar::{OarInstallation, TurnRecord},
};

use super::{
    AgentIdentity, El, ScrollSpec, State, Tx, agent_runtime_form, button, button_face, col, ink,
    label, line, muted, paper, row, sidebar, text, type_,
};

pub(super) struct ComputerPage {
    runtimes: HashMap<i64, RuntimeSummary>,
    oar_inventory: Vec<OarInstallation>,
    log: Option<(i64, String, Vec<TurnRecord>)>,
}

impl State {
    pub(super) fn show_computers(&mut self) {
        if self.computer_page.is_some() {
            if self.search.is_some() {
                self.close_search();
            }
            return;
        }
        match self.db.agent_runtime_summaries() {
            Ok(runtimes) => {
                self.clear_directory_navigation();
                self.computer_page = Some(ComputerPage {
                    runtimes,
                    oar_inventory: raft_rune::oar::discover_installations(),
                    log: None,
                });
                self.error = None;
            }
            Err(error) => self.error = Some(format!("Could not load local runtimes. {error}")),
        }
    }

    pub(super) fn refresh_computer_runtimes(&mut self) {
        if let Some(computer) = &mut self.computer_page {
            match self.db.agent_runtime_summaries() {
                Ok(runtimes) => computer.runtimes = runtimes,
                Err(error) if self.error.is_none() => {
                    self.error = Some(format!("Could not load local runtimes. {error}"));
                }
                Err(_) => {}
            }
        }
    }

    fn set_computer_wakes_paused(&mut self, member: i64, paused: bool) {
        self.error = self
            .db
            .set_agent_wake_paused(member, paused)
            .err()
            .map(|error| format!("Could not change automatic wakeups. {error}"));
        self.refresh_computer_runtimes();
    }

    fn refresh_oar_inventory(&mut self) {
        if let Some(computer) = &mut self.computer_page {
            computer.oar_inventory = raft_rune::oar::discover_installations();
        }
    }

    fn toggle_local_api_server(&mut self) {
        if let Some(mut server) = self.api_server.take() {
            server.stop();
            self.error = None;
            return;
        }
        let Some(path) = self.db.file_path().map(std::path::Path::to_path_buf) else {
            self.error =
                Some("Open a saved SQLite workspace to start the local API server.".into());
            return;
        };
        let started =
            raft_rune::server_interop::RaftHttpServer::start(path.clone(), "127.0.0.1:4080", None)
                .or_else(|_| {
                    raft_rune::server_interop::RaftHttpServer::start(path, "127.0.0.1:0", None)
                });
        match started {
            Ok(server) => {
                self.api_server = Some(server);
                self.error = None;
            }
            Err(error) => {
                self.error = Some(format!("Could not start the local API server. {error}"));
            }
        }
    }

    fn create_local_api_token(&mut self) {
        match self.db.create_api_token(self.local_member.id, "desktop") {
            Ok((_, raw)) => {
                self.created_api_token = Some(raw);
                self.error = None;
            }
            Err(error) => {
                self.error = Some(format!("Could not create an API token. {error}"));
            }
        }
    }

    fn show_computer_log(&mut self, member: i64, tx: &mut Tx) {
        let records = self
            .db
            .file_path()
            .and_then(|path| raft_rune::oar::read_turn_records(path, member, 10).ok())
            .unwrap_or_default();
        match self.load_worker_log(member) {
            Ok(log) => {
                if let Some(computer) = &mut self.computer_page {
                    computer.log = Some((member, log, records));
                    self.error = None;
                    tx.scroll_into_view("computer-worker-log");
                }
            }
            Err(error) => self.error = Some(format!("Could not open the worker log. {error}")),
        }
    }
}

pub(super) fn view(s: &State, computer: &ComputerPage) -> El {
    let mut content = col().gap(12.0).grow(1.0).min_h(0.0);
    if let Some(error) = &s.error {
        content = content.child(label(error.clone(), super::desktop_theme::danger_strong()));
    }
    if let Some((edit, agent)) = s.runtime_edit.as_ref().and_then(|edit| {
        s.agents
            .iter()
            .find(|agent| agent.member.id == edit.member)
            .map(|agent| (edit, agent))
    }) {
        content = content.child(agent_runtime_form(edit, &agent.handle));
    } else {
        let platform = match std::env::consts::OS {
            "windows" => "Windows",
            "macos" => "macOS",
            "linux" => "Linux",
            other => other,
        };
        let mut device = col()
            .gap(6.0)
            .padding(12.0)
            .border(1.0, line())
            .radius(6.0)
            .child(text("This computer").font(type_::LABEL).color(ink()))
            .child(label(
                format!("{platform} · {}", std::env::consts::ARCH),
                muted(),
            ));
        if let Some(path) = s.db.file_path() {
            device = device
                .child(label("Workspace database", ink()))
                .child(label(path.display().to_string(), muted()));
        }
        let mut server_row = row().gap(8.0).items_center().flex_wrap();
        if let Some(server) = &s.api_server {
            server_row = server_row
                .child(
                    super::el()
                        .size(8.0, 8.0)
                        .radius(4.0)
                        .fill(super::desktop_theme::success_color()),
                )
                .child(
                    label(
                        format!("API server listening on {}", server.base_url()),
                        ink(),
                    )
                    .key("computer-api-server-url"),
                )
                .child(button(
                    "computer-toggle-api-server",
                    "Stop API server",
                    State::toggle_local_api_server,
                ));
        } else {
            server_row = server_row
                .child(label("Local Raft HTTP API server stopped", muted()))
                .child(button(
                    "computer-toggle-api-server",
                    "Start API server",
                    State::toggle_local_api_server,
                ));
        }
        server_row = server_row.child(button(
            "computer-create-api-token",
            "New API token",
            State::create_local_api_token,
        ));
        device = device.child(server_row);
        if let Some(token) = &s.created_api_token {
            device = device.child(
                label(format!("Bearer token (copy now): {token}"), ink())
                    .key("computer-created-api-token"),
            );
        }
        content = content.child(device);
        let installed_count = computer
            .oar_inventory
            .iter()
            .filter(|item| item.installed)
            .count();
        let mut oar_card = col()
            .key("computer-oar-inventory")
            .gap(6.0)
            .padding(12.0)
            .fill(super::desktop_theme::card())
            .border(1.0, line())
            .radius(6.0)
            .child(
                row()
                    .gap(8.0)
                    .items_center()
                    .child(
                        text(format!(
                            "OAR runtimes ({installed_count} of {} detected)",
                            computer.oar_inventory.len()
                        ))
                        .font(type_::LABEL)
                        .color(ink())
                        .grow(1.0),
                    )
                    .child(button(
                        "computer-refresh-oar",
                        "Refresh",
                        State::refresh_oar_inventory,
                    )),
            );
        let mut chips = row().gap(6.0).flex_wrap();
        for item in &computer.oar_inventory {
            let dot_color = if item.installed {
                super::desktop_theme::success_color()
            } else {
                muted()
            };
            chips = chips.child(
                row()
                    .key(format!("oar-runtime-{}", item.id))
                    .gap(4.0)
                    .items_center()
                    .px(6.0)
                    .py(3.0)
                    .radius(4.0)
                    .border(1.0, line())
                    .child(super::el().size(6.0, 6.0).radius(3.0).fill(dot_color))
                    .child(label(
                        item.display_name.clone(),
                        if item.installed { ink() } else { muted() },
                    )),
            );
        }
        oar_card = oar_card.child(chips);
        content = content.child(oar_card);
        if let Some((member, log, records)) = &computer.log
            && let Some(agent) = s.agents.iter().find(|agent| agent.member.id == *member)
        {
            content = content.child(log_panel(agent, log, records));
        }
        content = content.child(text("Agent runtimes").font(type_::LABEL).color(ink()));
        if s.agents.is_empty() {
            content = content.child(label("No agents registered.", muted()));
        }
        for agent in &s.agents {
            content = content.child(runtime_row(
                s,
                agent,
                computer.runtimes.get(&agent.member.id),
            ));
        }
    }
    row()
        .w_full()
        .h_full()
        .fill(paper())
        .child(sidebar(s))
        .child(
            col()
                .key("computers-page")
                .grow(1.0)
                .min_w(0.0)
                .h_full()
                .padding(24.0)
                .gap(12.0)
                .child(text("Computers").font(type_::TITLE).color(ink()))
                .child(content.scroll(ScrollSpec::default())),
        )
}

fn runtime_row(s: &State, agent: &AgentIdentity, runtime: Option<&RuntimeSummary>) -> El {
    let member = agent.member.id;
    let mut card = col()
        .key(format!("computer-runtime-{member}"))
        .gap(8.0)
        .padding(12.0)
        .border(1.0, line())
        .radius(6.0)
        .child(
            row()
                .gap(8.0)
                .items_center()
                .child(label(agent.member.display_name.clone(), ink()))
                .child(label(format!("@{}", agent.handle), muted())),
        );
    let settings = button(
        format!("computer-configure-{member}"),
        if runtime.is_some() {
            "Runtime settings"
        } else {
            "Set up runtime"
        },
        move |s| s.edit_agent_runtime(member),
    );
    let Some(runtime) = runtime else {
        return card.child(row().child(settings));
    };
    let running = s.workers.get(&member);
    let status = running.map_or_else(
        || {
            s.worker_status
                .get(&member)
                .cloned()
                .unwrap_or_else(|| "Idle".into())
        },
        |worker| format!("Running · PID {}", worker.id()),
    );
    let wakes = match runtime.wakes {
        WakeState::Disabled => "Automatic wakeups off",
        WakeState::Ready => "Automatic wakeups on",
        WakeState::Paused => "Automatic wakeups paused",
    };
    let status_dot = if running.is_some() {
        super::desktop_theme::success_color()
    } else if runtime.wakes == WakeState::Paused {
        super::desktop_theme::warning_color()
    } else {
        muted()
    };
    let runtime_label = if runtime.model.is_empty() {
        raft_rune::oar::display_name(&runtime.runtime_kind).to_owned()
    } else {
        format!(
            "{} · {}",
            raft_rune::oar::display_name(&runtime.runtime_kind),
            runtime.model
        )
    };
    card = card
        .fill(super::desktop_theme::card())
        .child(
            row()
                .gap(6.0)
                .items_center()
                .child(super::el().size(8.0, 8.0).radius(4.0).fill(status_dot))
                .child(label(status, ink()))
                .child(label(format!("· {runtime_label}"), muted())),
        )
        .child(label(wakes, muted()).key(format!("computer-wake-state-{member}")))
        .child(label(runtime.program.clone(), muted()));
    if !runtime.directory.is_empty() {
        card = card.child(label(runtime.directory.clone(), muted()));
    }
    let lifecycle = if running.is_some() {
        button(format!("computer-stop-{member}"), "Stop", move |s| {
            s.stop_agent_worker(member)
        })
    } else {
        button(format!("computer-start-{member}"), "Start", move |s| {
            s.start_agent_worker(member)
        })
    };
    let mut actions = row()
        .gap(8.0)
        .flex_wrap()
        .child(lifecycle)
        .child(settings)
        .child(
            button_face(format!("computer-log-{member}"), "View log")
                .on_press_tx(move |s: &mut State, tx| s.show_computer_log(member, tx)),
        );
    match runtime.wakes {
        WakeState::Ready => {
            actions = actions.child(button(
                format!("computer-pause-{member}"),
                "Pause wakeups",
                move |s| {
                    s.set_computer_wakes_paused(member, true);
                },
            ));
        }
        WakeState::Paused => {
            actions = actions.child(button(
                format!("computer-resume-{member}"),
                "Resume wakeups",
                move |s| {
                    s.set_computer_wakes_paused(member, false);
                },
            ));
        }
        WakeState::Disabled => {}
    }
    card.child(actions)
}

fn log_panel(agent: &AgentIdentity, log: &str, records: &[TurnRecord]) -> El {
    let member = agent.member.id;
    let mut panel = col()
        .key("computer-worker-log")
        .gap(8.0)
        .padding(12.0)
        .border(1.0, line())
        .radius(6.0)
        .child(
            row()
                .gap(8.0)
                .items_center()
                .flex_wrap()
                .child(label(format!("Worker log for @{}", agent.handle), ink()).grow(1.0))
                .child(
                    button_face("computer-refresh-log", "Refresh log")
                        .on_press_tx(move |s: &mut State, tx| s.show_computer_log(member, tx)),
                )
                .child(button("computer-close-log", "Close log", |s| {
                    if let Some(computer) = &mut s.computer_page {
                        computer.log = None;
                        s.error = None;
                    }
                })),
        );
    if !records.is_empty() {
        let mut turns = col().gap(2.0);
        turns = turns.child(label("Recent OAR turns", muted()));
        for record in records.iter().rev().take(5) {
            let wake_info = match (&record.wake_kind, &record.wake_target) {
                (Some(kind), Some(target)) => format!("{kind} on {target}"),
                _ => "manual start".into(),
            };
            turns = turns.child(label(
                format!(
                    "PID {} · {} · {} ({})",
                    record.pid, record.runtime, wake_info, record.status
                ),
                muted(),
            ));
        }
        panel = panel.child(turns);
    }
    panel.child(
        col()
            .max_h(200.0)
            .scroll(ScrollSpec::default())
            .child(label(
                if log.is_empty() {
                    "No worker output yet."
                } else {
                    log
                },
                ink(),
            )),
    )
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use raft_rune::agent_runtime::RuntimeConfig;
    use rune::{Env, Runtime};

    use crate::{State, Workspace};

    #[test]
    fn rune_computer_controls_local_workers_and_queued_wakeups() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let member = db.register_agent("reviewer", "Reviewer").unwrap();
        let direct = db.open_direct_conversation(member).unwrap();
        let (program, arguments) = if cfg!(windows) {
            (
                "powershell.exe",
                "-NoProfile\n-NonInteractive\n-Command\n[Console]::WriteLine('Worker output'); Start-Sleep -Seconds 20",
            )
        } else {
            ("sh", "-c\nprintf '%s\\n' 'Worker output'; exec sleep 20")
        };
        db.save_agent_runtime(
            member,
            &RuntimeConfig {
                program: program.into(),
                arguments: arguments.into(),
                directory: folder.path().to_str().unwrap().into(),
                wake_on_direct: true,
                ..RuntimeConfig::default()
            },
        )
        .unwrap();
        let mut state = State::load(db).unwrap();
        state.test_worker_cli = Some(std::env::current_exe().unwrap());
        let mut rt = Runtime::new(
            state,
            crate::view,
            (1200.0, 800.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            rt.update(|_, tx| tx.scroll_into_view(key.to_owned()));
            for _ in 0..24 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, "show-computers");
        press(&mut rt, &format!("computer-configure-{member}"));
        assert!(rt.find("runtime-program").is_some());
        press(&mut rt, "cancel-agent-runtime");
        press(&mut rt, &format!("computer-start-{member}"));
        let pid = rt.state.workers[&member].id();
        press(&mut rt, &format!("computer-pause-{member}"));
        assert_eq!(rt.state.workers[&member].id(), pid);
        let message = rt
            .state
            .db
            .post_message(direct, None, "Please check this")
            .unwrap();
        assert!(
            rt.state
                .db
                .pending_agent_wakes(Some(member))
                .unwrap()
                .is_empty()
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !rt
            .state
            .load_worker_log(member)
            .unwrap()
            .contains("Worker output")
        {
            assert!(Instant::now() < deadline, "Worker did not produce output");
            std::thread::sleep(Duration::from_millis(20));
        }
        press(&mut rt, &format!("computer-log-{member}"));
        assert!(rt.find("computer-worker-log").is_some());
        assert!(
            rt.state
                .computer_page
                .as_ref()
                .unwrap()
                .log
                .as_ref()
                .unwrap()
                .1
                .contains("Worker output")
        );
        press(&mut rt, "computer-close-log");
        press(&mut rt, &format!("computer-stop-{member}"));
        assert!(!rt.state.workers.contains_key(&member));
        press(&mut rt, &format!("computer-resume-{member}"));
        rt.update(|s, _| {
            assert!(s.poll_agent_wakes());
            let wake = s.workers[&member].wake.as_ref().unwrap();
            assert_eq!(wake.message, Some(message));
        });
        press(&mut rt, &format!("computer-stop-{member}"));
        assert!(!rt.state.workers.contains_key(&member));
        press(&mut rt, &format!("channel-{direct}"));
        assert!(rt.find("computers-page").is_none());
    }
}

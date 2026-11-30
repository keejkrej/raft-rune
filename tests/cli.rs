use std::{
    io::Write,
    process::{Command, Stdio},
};

use raft_rune::{
    agent_runtime::{RuntimeConfig, WorkerLease, log_path},
    workspace::Workspace,
};

#[test]
fn cli_server_import_reconstructs_hosted_threads_and_files_across_zip_volumes() {
    use raft_rune::references::Reference;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use zip::{ZipWriter, write::SimpleFileOptions};

    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("Raft part 1.zip");
    let final_volume = temp.path().join("Raft part 2.zip");
    let output = temp.path().join("Imported.sqlite3");
    let zip = |path: &std::path::Path, entries: &[(&str, &[u8])]| {
        let mut file = ZipWriter::new(std::fs::File::create(path).unwrap());
        for (name, bytes) in entries {
            file.start_file(
                *name,
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated),
            )
            .unwrap();
            file.write_all(bytes).unwrap();
        }
        file.finish().unwrap();
    };
    let root = json!({
        "id": "root", "conversationId": "main", "createdAt": "2026-11-01T10:00:00.000Z",
        "authorType": "user", "authorId": "owner", "content": "Weekly plan",
        "retracted": false, "threadConversationId": "thread", "attachments": []
    });
    let root_line = format!("{root}\n");
    zip(
        &first,
        &[(
            "conversations/general-main/2026-11.jsonl",
            root_line.as_bytes(),
        )],
    );
    let earlier = std::fs::read(&first).unwrap();
    let manifest = json!({
        "formatVersion": 1, "kind": "server", "serverId": "workspace", "requesterUserId": "owner",
        "volume": 2, "earlierVolumes": [{"index": 1, "sizeBytes": earlier.len(),
            "sha256": format!("{:x}", Sha256::digest(&earlier)), "entries": 1}],
        "missingFiles": ["files/missing-lost.txt"]
    });
    let channels = json!({
        "server": { "id": "workspace", "name": "Editorial", "slug": "editorial" },
        "conversations": [
            {"id": "thread", "type": "thread", "name": "thread", "parentConversationId": "main",
             "parentMessageId": "root", "archived": false, "path": "conversations/thread-thread/"},
            {"id": "cut-thread", "type": "thread", "name": "thread", "parentConversationId": "main",
             "parentMessageId": "cut-root", "archived": false, "path": "conversations/thread-cut-thread/"},
            {"id": "main", "type": "channel", "name": "general", "archived": false,
             "path": "conversations/general-main/"},
            {"id": "old", "type": "channel", "name": "Older work", "archived": true,
             "path": "conversations/older-work-old/"}
        ]
    });
    let users = json!([
        {"id": "owner", "type": "user", "displayName": "Olive"},
        {"id": "reviewer", "type": "agent", "displayName": "Reviewer"}
    ]);
    let retracted = json!({
        "id": "old-root", "conversationId": "main", "createdAt": "2026-11-01T10:30:00.000Z",
        "authorType": "user", "authorId": "owner", "retracted": true,
        "content": null, "attachments": []
    });
    let reply = json!({
        "id": "reply", "conversationId": "thread", "createdAt": "2026-11-01T11:00:00.000Z",
        "authorType": "agent", "authorId": "reviewer", "retracted": false,
        "content": "Draft looks good", "reactions": [{"emoji": "❤️", "count": 3}, {"emoji": "🙂", "count": 2}],
        "attachments": [
            {"filename": "notes.txt", "file": "files/notes-notes.txt", "sizeBytes": 5},
            {"filename": "lost.txt", "file": "files/missing-lost.txt", "sizeBytes": 6}
        ]
    });
    let late_reply = json!({
        "id": "late-reply", "conversationId": "cut-thread", "createdAt": "2026-11-01T12:00:00.000Z",
        "authorType": "agent", "authorId": "reviewer", "retracted": false,
        "content": "Reply to an older post", "attachments": [],
    });
    zip(
        &final_volume,
        &[
            ("manifest.json", &serde_json::to_vec(&manifest).unwrap()),
            ("channels.json", &serde_json::to_vec(&channels).unwrap()),
            ("users.json", &serde_json::to_vec(&users).unwrap()),
            (
                "conversations/general-main/2026-11.part2.jsonl",
                format!("{retracted}\n").as_bytes(),
            ),
            (
                "conversations/thread-thread/2026-11.jsonl",
                format!("{reply}\n").as_bytes(),
            ),
            (
                "conversations/thread-cut-thread/2026-11.jsonl",
                format!("{late_reply}\n").as_bytes(),
            ),
            ("files/notes-notes.txt", b"notes"),
        ],
    );
    let command = || {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_raft"));
        cli.env_remove("RAFT_AGENT")
            .args(["server", "import", "--out"])
            .arg(&output)
            .arg(&final_volume);
        cli
    };
    assert!(!command().output().unwrap().status.success());
    assert!(!output.exists());
    let imported = command().arg(&first).output().unwrap();
    assert!(
        imported.status.success(),
        "{}",
        String::from_utf8_lossy(&imported.stderr)
    );
    assert!(String::from_utf8_lossy(&imported.stdout).contains("unavailable in the export: 1"));
    let db = Workspace::open(&output).unwrap();
    let general = db
        .channels()
        .unwrap()
        .into_iter()
        .find(|channel| channel.name == "general")
        .unwrap();
    assert!(
        db.channels()
            .unwrap()
            .iter()
            .any(|channel| channel.name == "Older work" && channel.archived)
    );
    assert_eq!(db.workspace_profile().unwrap().name, "Editorial");
    assert_eq!(db.local_member().unwrap().display_name, "Olive");
    let messages = db.messages(general.id, None).unwrap();
    assert_eq!(messages[0].body, "Weekly plan");
    let raw = rusqlite::Connection::open(&output).unwrap();
    let retracted_count: i64 = raw.query_row(
        "SELECT count(*) FROM messages WHERE deleted_at IS NOT NULL AND body = 'Message deleted'",
        [],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(retracted_count, 1);
    let replies = db.messages(general.id, Some(messages[0].id)).unwrap();
    let reply = &replies[0];
    assert_eq!(reply.body, "Draft looks good");
    assert_eq!(reply.author.display_name, "Reviewer");
    let heart = reply
        .reactions
        .iter()
        .find(|reaction| reaction.key == "heart")
        .unwrap();
    assert_eq!(heart.imported_count, 3);
    assert!(heart.members.is_empty());
    db.set_reaction(general.id, reply.id, "❤️", true).unwrap();
    let current = db
        .message_at(general.id, Some(messages[0].id), reply.id)
        .unwrap()
        .unwrap();
    let heart = current
        .reactions
        .iter()
        .find(|reaction| reaction.key == "heart")
        .unwrap();
    assert_eq!(heart.count(), 4);
    assert_eq!(heart.members[0].display_name, "Olive");
    db.set_reaction(general.id, reply.id, "heart", false)
        .unwrap();
    let permalink = "https://raft.example/s/editorial/channel/main?msg=reply&thread=main%3Aroot";
    let owner = db.local_member().unwrap().id;
    assert!(matches!(db.resolve_hosted_link(owner, permalink).unwrap(),
        Some(Reference::Message(channel, id)) if channel == general.id && id == reply.id));
    assert!(
        db.resolve_hosted_link(owner, &permalink.replace("editorial", "foreign"))
            .unwrap()
            .is_none()
    );
    assert!(
        db.resolve_hosted_link(owner, &permalink.replace("%3Aroot", "%3Acut-root"))
            .unwrap()
            .is_none()
    );
    let cut_link = "/s/editorial/channel/main?msg=late-reply&thread=main%3Acut-root";
    assert!(matches!(db.resolve_hosted_link(owner, cut_link).unwrap(),
        Some(Reference::Message(channel, _)) if channel == general.id));
    let cut_root = "/s/editorial/channel/main?thread=main%3Acut-root";
    assert!(matches!(db.resolve_hosted_link(owner, cut_root).unwrap(),
        Some(Reference::Channel(channel, Some(id))) if channel == general.id && id != messages[0].id));
    assert!(
        db.resolve_hosted_link(owner, "/s/editorial/channel/main?msg=cut-root")
            .unwrap()
            .is_none()
    );
    let resolved = Command::new(env!("CARGO_BIN_EXE_raft"))
        .env("RAFT_WORKSPACE", &output)
        .env_remove("RAFT_AGENT")
        .args(["message", "resolve", permalink])
        .output()
        .unwrap();
    assert!(
        resolved.status.success(),
        "{}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    let printout = String::from_utf8(resolved.stdout).unwrap();
    assert!(printout.contains("3 reactions from the hosted archive"));
    assert!(!printout.contains("Olive"));
    assert_eq!(
        db.attachment_bytes(replies[0].attachments[0].id).unwrap(),
        b"notes"
    );
    assert!(
        db.unread_conversations(db.local_member().unwrap().id)
            .unwrap()
            .is_empty()
    );
    assert!(!command().arg(&first).output().unwrap().status.success());
}

#[test]
fn cli_server_export_saves_a_reopenable_owner_copy() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("Original.sqlite3");
    let output = temp.path().join("Copy.sqlite3");
    let db = Workspace::open(&source).unwrap();
    let channel = db.channels().unwrap()[0].id;
    db.post_message(channel, None, "Keep this history").unwrap();
    let command = || {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_raft"));
        cli.env("RAFT_WORKSPACE", &source)
            .env_remove("RAFT_AGENT")
            .args(["server", "export", "--out"])
            .arg(&output);
        cli
    };
    let refused = command().env("RAFT_AGENT", "reviewer").output().unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("owner"));
    assert!(!output.exists());
    let copied = command().output().unwrap();
    assert!(
        copied.status.success(),
        "{}",
        String::from_utf8_lossy(&copied.stderr)
    );
    let copy = Workspace::open(&output).unwrap();
    assert_eq!(
        copy.messages(channel, None).unwrap()[0].body,
        "Keep this history"
    );
    assert!(!command().output().unwrap().status.success());
}

#[test]
fn cli_server_profile_edits_and_inventory_respect_workspace_access() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("Workspace.sqlite3");
    let db = Workspace::open(&path).unwrap();
    let owner = db.local_member().unwrap().id;
    db.register_agent("reviewer", "Reviewer").unwrap();
    db.create_channel_with_visibility(owner, "private-tasks", "", true)
        .unwrap();
    let old = db.create_channel("past-work").unwrap();
    db.set_channel_archived(old, true).unwrap();
    let avatar = temp.path().join("avatar.png");
    image::RgbImage::from_pixel(512, 256, image::Rgb([19u8, 38, 57]))
        .save(&avatar)
        .unwrap();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_raft"))
            .env("RAFT_WORKSPACE", &path)
            .env_remove("RAFT_AGENT")
            .arg("server")
            .args(args)
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| {
        let result = cli(args);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    let before = run(&["info"]);
    assert!(before.lines().next() == Some("Workspace"));
    let id = before.lines().find(|line| line.starts_with("id=")).unwrap();
    assert!(
        !cli(&[
            "update",
            "--name",
            " ",
            "--avatar-file",
            avatar.to_str().unwrap()
        ])
        .status
        .success()
    );
    assert!(db.workspace_profile().unwrap().avatar.is_none());
    run(&[
        "update",
        "--name",
        "Editorial",
        "--avatar-file",
        avatar.to_str().unwrap(),
    ]);
    let profile = db.workspace_profile().unwrap();
    let image = image::load_from_memory(&profile.avatar.unwrap()).unwrap();
    assert_eq!((image.width(), image.height()), (256, 128));
    let after = run(&["info", "--full"]);
    assert!(after.lines().next() == Some("Editorial"));
    assert!(after.contains(id) && after.contains("avatar=yes"));
    assert!(after.contains("#private-tasks private") && after.contains("#past-work archived"));
    let agent = run(&[
        "info",
        "--channels",
        "--joined",
        "--agents",
        "--as-agent",
        "reviewer",
    ]);
    assert!(agent.contains("#general") && agent.contains("@reviewer"));
    assert!(!agent.contains("#private-tasks") && !agent.contains("#past-work"));
    assert!(
        !cli(&["update", "--name", "Agent edit", "--as-agent", "reviewer"])
            .status
            .success()
    );
    run(&["update", "--remove-avatar"]);
    let profile = db.workspace_profile().unwrap();
    assert_eq!(profile.name, "Editorial");
    assert!(profile.avatar.is_none());
}

#[test]
fn cli_uses_the_recent_local_workspace_unless_explicitly_overridden() {
    use raft_rune::workspace_directory::LocalWorkspaces;

    let temp = tempfile::tempdir().unwrap();
    let appdata = temp.path().join("raft-rune");
    std::fs::create_dir(&appdata).unwrap();
    let default = appdata.join("workspace.sqlite3");
    let recent = temp.path().join("recent.sqlite3");
    let registry = LocalWorkspaces::new(appdata.join("workspaces.sqlite3"));
    Workspace::open(&default)
        .unwrap()
        .create_channel("default-only")
        .unwrap();
    Workspace::open(&recent)
        .unwrap()
        .create_channel("recent-only")
        .unwrap();
    registry
        .remember_switch(Some(&default), &recent.canonicalize().unwrap())
        .unwrap();
    let list = |explicit: Option<&std::path::Path>| {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_raft"));
        cli.env("LOCALAPPDATA", temp.path())
            .env_remove("RAFT_AGENT")
            .env_remove("RAFT_WORKSPACE")
            .args(["channel", "list"]);
        if let Some(path) = explicit {
            cli.env("RAFT_WORKSPACE", path);
        }
        let result = cli.output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    assert!(list(None).contains("#recent-only"));
    assert!(!list(None).contains("#default-only"));
    assert!(list(Some(&default)).contains("#default-only"));
    std::fs::rename(&recent, temp.path().join("moved.sqlite3")).unwrap();
    assert!(list(None).contains("#default-only"));
    assert!(!recent.exists());
}

#[test]
fn cli_resolves_exact_messages_and_reads_bounded_history_without_skipping_unread() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workspace.sqlite3");
    let db = Workspace::open(&path).unwrap();
    let channel = db.channels().unwrap()[0].id;
    let owner = db.local_member().unwrap().id;
    let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
    let oldest = db.post_message(channel, None, "First public note").unwrap();
    db.post_message_as(channel, None, "My own note", reviewer)
        .unwrap();
    let center = db
        .post_message(channel, None, "Middle public note")
        .unwrap();
    let newest = db
        .post_message(channel, None, "Latest public note")
        .unwrap();
    let reply = db
        .post_message(channel, Some(center), "Exact thread reply")
        .unwrap();
    let restricted = db
        .create_channel_with_visibility(owner, "briefing", "", true)
        .unwrap();
    let private = db.post_message(restricted, None, "Private source").unwrap();
    let forward = db
        .forward_message(restricted, private, channel, "Forwarding note")
        .unwrap();
    db.delete_message(restricted, private).unwrap();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_raft"))
            .env("RAFT_WORKSPACE", &path)
            .env("RAFT_AGENT", "reviewer")
            .args(args)
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| {
        let output = cli(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let resolved = run(&["message", "resolve", &format!("#general msg={reply}")]);
    assert!(resolved.contains(&format!("#general:{center} msg={reply}")));
    assert!(resolved.contains("Exact thread reply"));
    let workspace = db.artifact_workspace_id().unwrap();
    let scoped = raft_rune::references::workspace_message_link(&workspace, channel, reply);
    assert_eq!(run(&["message", "resolve", &scoped]), resolved);
    let wrong = raft_rune::references::workspace_message_link(
        "00000000000000000000000000000000",
        channel,
        reply,
    );
    assert!(!cli(&["message", "resolve", &wrong]).status.success());
    let missing = db
        .post_message(restricted, None, "Invisible private note")
        .unwrap();
    let private_link =
        raft_rune::references::workspace_message_link(&workspace, restricted, missing);
    assert!(!cli(&["message", "resolve", &private_link]).status.success());
    assert!(
        !cli(&["message", "resolve", &missing.to_string()])
            .status
            .success()
    );
    assert!(
        !cli(&["message", "resolve", &private.to_string()])
            .status
            .success()
    );
    assert!(
        !cli(&[
            "message",
            "resolve",
            &format!("#general:{oldest} msg={reply}")
        ])
        .status
        .success()
    );
    let forwarded = run(&[
        "message",
        "resolve",
        &forward.to_string(),
        "--forwarded",
        "1",
    ]);
    assert!(forwarded.contains("Private source"));
    assert!(!forwarded.contains("Forwarding note"));

    let center_id = center.to_string();
    let around = run(&[
        "message", "read", "--target", "#general", "--around", &center_id, "--limit", "3",
    ]);
    assert!(
        around.contains("My own note")
            && around.contains("Middle public note")
            && around.contains("Latest public note")
    );
    assert!(!around.contains("First public note") && !around.contains("Forwarding note"));
    let before = run(&[
        "message", "read", "--target", "#general", "--before", &center_id, "--limit", "1",
    ]);
    assert!(before.contains("My own note") && before.contains("Older: --before"));
    let after = run(&[
        "message",
        "read",
        "--channel",
        "#general",
        "--after",
        "0",
        "--limit",
        "1",
    ]);
    assert!(
        after.contains("First public note") && after.contains(&format!("Newer: --after {oldest}"))
    );
    assert_eq!(db.read_position(reviewer, channel, None).unwrap(), 0);
    let unread = [
        "message", "read", "--target", "#general", "--unread", "--limit", "2",
    ];
    let first = run(&unread);
    assert!(
        first.contains("First public note")
            && first.contains("Middle public note")
            && first.contains("Newer: --unread")
    );
    assert!(!first.contains("My own note") && !first.contains("Latest public note"));
    assert_eq!(db.read_position(reviewer, channel, None).unwrap(), center);
    let second = run(&unread);
    assert!(
        second.contains(&newest.to_string())
            && second.contains("Latest public note")
            && second.contains("Forwarding note")
    );
    assert!(run(&unread).is_empty());
    assert_eq!(db.read_position(reviewer, channel, None).unwrap(), forward);
}

#[test]
fn channel_join_and_role_commands_control_posting_and_administration() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workspace.sqlite3");
    let db = Workspace::open(&path).unwrap();
    let creator = db.register_agent("creator", "Creator").unwrap();
    let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
    let cli = |member: &str, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_raft"))
            .env("RAFT_WORKSPACE", &path)
            .env("RAFT_AGENT", member)
            .args(args)
            .output()
            .unwrap()
    };
    let run = |member, args: &[&str]| {
        let output = cli(member, args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let target = "#release";
    run("creator", &["channel", "create", "--name", "release"]);
    let channel = db
        .channels()
        .unwrap()
        .into_iter()
        .find(|channel| channel.name == "release")
        .unwrap()
        .id;
    let send = [
        "message",
        "send",
        "--target",
        target,
        "--text",
        "Notes for release",
    ];
    run("creator", &send);
    let read = ["message", "read", "--target", target];
    assert!(run("reviewer", &read).contains("Notes for release"));
    assert!(!cli("reviewer", &send).status.success());
    assert!(
        db.post_message_as(channel, None, "Needs membership", reviewer)
            .is_err()
    );
    run("reviewer", &["channel", "join", "--target", target]);
    run("reviewer", &send);
    let archive = ["channel", "archive", "--target", target];
    let promote = [
        "channel",
        "set-role",
        "--target",
        target,
        "--agent",
        "@reviewer",
        "--role",
        "admin",
    ];
    assert!(!cli("reviewer", &archive).status.success());
    assert!(!cli("reviewer", &promote).status.success());
    run("creator", &promote);
    let roster = run("creator", &["channel", "members", target]);
    assert!(roster.contains("@creator  Creator  channel role=admin"));
    assert!(roster.contains("@reviewer  Reviewer  channel role=admin"));
    run("reviewer", &archive);
    run("reviewer", &["channel", "unarchive", "--target", target]);
    run(
        "reviewer",
        &[
            "channel",
            "update",
            "--target",
            target,
            "--description",
            "Ship notes",
        ],
    );
    assert!(
        !cli(
            "reviewer",
            &["channel", "update", "--target", target, "--private"]
        )
        .status
        .success()
    );
    let general = db
        .channels()
        .unwrap()
        .into_iter()
        .find(|channel| channel.name == "general")
        .unwrap()
        .id;
    assert!(db.member_can_write_channel(reviewer, general).unwrap());
    assert!(db.set_channel_archived_as(reviewer, general, true).is_err());

    run(
        "creator",
        &[
            "channel",
            "set-role",
            "--target",
            target,
            "--agent",
            "@reviewer",
            "--role",
            "member",
        ],
    );
    assert!(!cli("reviewer", &archive).status.success());
    run("reviewer", &["channel", "leave", "--target", target]);
    assert!(run("reviewer", &read).contains("Notes for release"));
    assert!(!cli("reviewer", &send).status.success());
    assert!(!run("creator", &["channel", "members", target]).contains("@reviewer"));
    run("creator", &["channel", "leave", "--target", target]);
    run("creator", &["channel", "join", "--target", target]);
    assert!(!cli("creator", &archive).status.success());
    assert!(db.member_can_write_channel(creator, channel).unwrap());
}

#[test]
fn private_channels_hide_history_artifacts_and_activity_after_member_removal() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workspace.sqlite3");
    let db = Workspace::open(&path).unwrap();
    let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
    db.save_agent_runtime(
        reviewer,
        &RuntimeConfig {
            program: "worker".into(),
            wake_on_mention: true,
            ..RuntimeConfig::default()
        },
    )
    .unwrap();

    let cli = |args: &[&str], as_agent: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_raft"));
        command
            .env("RAFT_WORKSPACE", &path)
            .env_remove("RAFT_AGENT")
            .args(args);
        if as_agent {
            command.env("RAFT_AGENT", "reviewer");
        }
        command.output().unwrap()
    };
    let run = |args: &[&str], as_agent| {
        let output = cli(args, as_agent);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    run(
        &["channel", "create", "--name", "prelaunch", "--private"],
        false,
    );
    let target = "#prelaunch";
    let info = ["channel", "info", target];
    let read = ["message", "read", "--target", target];
    let search = ["message", "search", "--query", "embargo"];
    let tasks = ["task", "list"];
    let list = ["channel", "list"];
    assert!(run(&info, false).contains("Visibility: private"));
    assert!(!run(&list, true).contains(target));
    assert!(!cli(&info, true).status.success());
    run(
        &[
            "channel",
            "add-member",
            "--target",
            target,
            "--agent",
            "@reviewer",
        ],
        false,
    );
    assert!(run(&["channel", "members", target], true).contains("@reviewer"));
    let channel = db
        .channels()
        .unwrap()
        .into_iter()
        .find(|channel| channel.name == "prelaunch")
        .unwrap()
        .id;
    let message = db
        .send_with_attachments(
            channel,
            None,
            "Embargo update @reviewer",
            &[raft_rune::workspace::PendingAttachment {
                name: "notes.md".into(),
                bytes: b"Embargo notes".to_vec(),
            }],
            false,
        )
        .unwrap();
    let attachment = db
        .message_at(channel, None, message)
        .unwrap()
        .unwrap()
        .attachments[0]
        .id;
    let export = directory.path().join("export.md");
    let attachment_id = attachment.to_string();
    let view = [
        "attachment",
        "view",
        &attachment_id,
        "--output",
        export.to_str().unwrap(),
    ];
    let (artifact, _) = db
        .save_attachment_as_artifact(db.local_member().unwrap().id, attachment)
        .unwrap();
    let artifact_id = format!("artifact:{artifact}");
    let artifact_read = ["artifact", "read", &artifact_id];
    db.create_task(channel, "Embargo task").unwrap();
    assert!(run(&read, true).contains("Embargo update"));
    assert!(run(&search, true).contains("Embargo update"));
    assert!(run(&tasks, true).contains("Embargo task"));
    assert!(run(&artifact_read, true).contains("notes.md"));
    run(&view, true);
    std::fs::remove_file(&export).unwrap();
    assert!(!db.pending_agent_wakes(Some(reviewer)).unwrap().is_empty());

    run(
        &[
            "channel",
            "remove-member",
            "--target",
            target,
            "--agent",
            "@reviewer",
        ],
        false,
    );
    for command in [
        info.as_slice(),
        read.as_slice(),
        artifact_read.as_slice(),
        view.as_slice(),
    ] {
        assert!(!cli(command, true).status.success());
    }
    assert!(!run(&search, true).contains("Embargo update"));
    assert!(!run(&tasks, true).contains("Embargo task"));
    assert!(!run(&["inbox", "check", "--view", "mentions"], true).contains("Embargo update"));
    assert!(db.pending_agent_wakes(Some(reviewer)).unwrap().is_empty());
    assert!(
        db.post_message_as(channel, None, "No longer a member", reviewer)
            .is_err()
    );

    run(
        &["channel", "update", "--target", target, "--public"],
        false,
    );
    assert!(run(&read, true).contains("Embargo update"));
    run(
        &["channel", "update", "--target", target, "--private"],
        false,
    );
    assert!(!cli(&read, true).status.success());
    assert!(run(&read, false).contains("Embargo update"));
    assert!(!export.exists());
}

#[test]
fn cli_message_reactions_are_scoped_to_each_member_and_visible_conversation() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workspace.sqlite3");
    let db = Workspace::open(&path).unwrap();
    let general = db.channels().unwrap()[0].id;
    let message = db.post_message(general, None, "Release notes").unwrap();
    let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
    db.register_agent("observer", "Observer").unwrap();
    let direct = db.open_direct_conversation(reviewer).unwrap();
    let private = db.post_message(direct, None, "Private note").unwrap();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_raft"))
            .env("RAFT_WORKSPACE", &path)
            .env_remove("RAFT_AGENT")
            .args(args)
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| {
        let output = cli(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let id = message.to_string();
    assert!(
        !cli(&[
            "message",
            "react",
            "--message-id",
            &private.to_string(),
            "--emoji",
            "❤️",
            "--as-agent",
            "observer"
        ])
        .status
        .success()
    );
    run(&[
        "message",
        "react",
        "--message-id",
        &private.to_string(),
        "--emoji",
        "❤️",
        "--as-agent",
        "reviewer",
    ]);
    let add = [
        "message",
        "react",
        "--message-id",
        &id,
        "--emoji",
        "❤",
        "--as-agent",
        "reviewer",
    ];
    run(&add);
    run(&add);
    run(&["message", "react", "--message-id", &id, "--emoji", "❤️"]);
    let read = ["message", "read", "--target", "#general", "--id", &id];
    assert!(run(&read).contains("❤️  You, Reviewer"));
    run(&[
        "message",
        "react",
        "--message-id",
        &id,
        "--emoji",
        "❤️",
        "--remove",
        "--as-agent",
        "observer",
    ]);
    assert_eq!(
        db.message_at(general, None, message)
            .unwrap()
            .unwrap()
            .reactions[0]
            .members
            .len(),
        2
    );
    run(&[
        "message",
        "react",
        "--message-id",
        &id,
        "--emoji",
        "❤",
        "--remove",
    ]);
    assert!(run(&read).contains("❤️  Reviewer"));
    assert!(
        !cli(&[
            "message",
            "react",
            "--message-id",
            &id,
            "--emoji",
            "two values"
        ])
        .status
        .success()
    );
    db.set_channel_archived(general, true).unwrap();
    assert!(!cli(&add).status.success());
    db.set_channel_archived(general, false).unwrap();
    db.delete_message(general, message).unwrap();
    assert!(!cli(&add).status.success());
}

#[test]
fn cli_channel_lifecycle_preserves_history_and_requires_the_owner() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workspace.sqlite3");
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_raft"))
            .env("RAFT_WORKSPACE", &path)
            .env_remove("RAFT_AGENT")
            .args(args)
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| {
        let output = cli(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    run(&[
        "channel",
        "create",
        "--name",
        "release",
        "--description",
        "Ship notes",
    ]);
    run(&[
        "agent", "register", "--handle", "reviewer", "--name", "Reviewer",
    ]);
    assert!(run(&["channel", "info", "#release", "--as-agent", "reviewer"]).contains("Ship notes"));
    let unauthorized = cli(&["channel", "archive", "#release", "--as-agent", "reviewer"]);
    assert!(!unauthorized.status.success());
    assert!(String::from_utf8_lossy(&unauthorized.stderr).contains("workspace owner"));
    run(&[
        "message",
        "send",
        "--target",
        "#release",
        "--text",
        "First release",
    ]);
    run(&[
        "channel", "update", "--target", "#release", "--name", "releases",
    ]);
    assert!(!cli(&["channel", "info", "#release"]).status.success());
    assert!(run(&["channel", "info", "--target", "#releases"]).contains("Ship notes"));
    run(&["channel", "archive", "--target", "#releases"]);
    assert!(run(&["channel", "info", "#releases"]).contains("Status: archived"));
    assert!(
        !cli(&[
            "message",
            "send",
            "--target",
            "#releases",
            "--text",
            "A second release"
        ])
        .status
        .success()
    );
    assert!(run(&["message", "read", "--target", "#releases"]).contains("First release"));
    run(&["channel", "unarchive", "#releases"]);
    assert!(run(&["channel", "info", "#releases"]).contains("Status: active"));
    run(&["channel", "update", "#releases", "--description", ""]);
    assert!(!run(&["channel", "info", "#releases"]).contains("Description:"));
}

#[test]
fn cli_trigger_feeds_inbox_and_reads_key_history() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workspace.sqlite3");
    let db = Workspace::open(&path).unwrap();
    let channel = db.channels().unwrap()[0].id;
    let root = db.post_message(channel, None, "Build discussion").unwrap();
    let reply = db
        .post_message(channel, Some(root), "Build output")
        .unwrap();
    let target = format!("#general:{root}");
    let message = reply.to_string();
    let command = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_raft"));
        command
            .env("RAFT_WORKSPACE", &path)
            .env_remove("RAFT_AGENT")
            .args(args);
        command
    };
    let run = |args: &[&str]| {
        let output = command(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let mut alert = command(&[
        "reminder",
        "trigger",
        "--key",
        "build.failed",
        "--title",
        "Build failed",
        "--details",
        "-",
        "--merge-window",
        "90s",
        "--channel",
        &target,
        "--message-id",
        &message,
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .spawn()
    .unwrap();
    alert
        .stdin
        .take()
        .unwrap()
        .write_all(b"exit status 1\nSee the compiler log\n")
        .unwrap();
    let alert = alert.wait_with_output().unwrap();
    assert!(alert.status.success());
    let text = String::from_utf8(alert.stdout).unwrap();
    assert!(text.contains("woke  build.failed"));
    let reference = text
        .split_whitespace()
        .find(|word| word.starts_with("reminder:"))
        .unwrap();
    assert!(run(&["inbox", "check"]).contains(reference));
    let shown = run(&["reminder", "show", "--id", reference]);
    let lifecycle = run(&["reminder", "log", "--id", reference]);
    assert!(lifecycle.contains("scheduled by owner  revision=1"));
    assert!(lifecycle.contains("fired by system  revision=2"));
    assert!(
        !command(&[
            "reminder",
            "log",
            "--id",
            reference,
            "--key",
            "build.failed"
        ])
        .output()
        .unwrap()
        .status
        .success()
    );
    assert!(shown.contains("See the compiler log"));
    assert!(shown.contains(&format!("source={target}  message-id={message}")));
    assert!(
        run(&[
            "reminder",
            "trigger",
            "--key",
            "build.failed",
            "--title",
            "Retry failed"
        ])
        .contains("merged  build.failed")
    );
    assert!(
        run(&[
            "reminder",
            "trigger",
            "--key",
            "build.failed",
            "--title",
            "Build retried",
            "--level",
            "log"
        ])
        .contains("recorded  build.failed")
    );
    let latest = run(&["reminder", "log", "--key", "build.failed", "--limit", "1"]);
    assert!(latest.contains("Build retried"));
    assert!(!latest.contains("Retry failed"));
    assert!(
        !command(&[
            "reminder",
            "trigger",
            "--key",
            "raft.local",
            "--title",
            "Reserved"
        ])
        .output()
        .unwrap()
        .status
        .success()
    );
}

#[test]
fn cli_task_delete_checks_authority_and_removes_dependent_data() {
    use raft_rune::workspace::{DraftTarget, PendingAttachment};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workspace.sqlite3");
    let db = Workspace::open(&path).unwrap();
    let channel = db.channels().unwrap()[0].id;
    let creator = db.register_agent("creator", "Creator").unwrap();
    let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
    db.save_agent_runtime(
        reviewer,
        &RuntimeConfig {
            program: "worker".into(),
            wake_on_assignment: true,
            ..Default::default()
        },
    )
    .unwrap();
    let task = db
        .create_task_as(channel, "Temporary task", creator)
        .unwrap();
    let original = db.tasks(channel).unwrap().pop().unwrap();
    let source = original.source_message_id.unwrap();
    let target = format!("#general:#{task}");
    let copied_link = raft_rune::references::workspace_task_link(
        &db.artifact_workspace_id().unwrap(),
        channel,
        task,
    );
    let file = PendingAttachment {
        name: "task.txt".into(),
        bytes: b"Task attachment".to_vec(),
    };
    let upload = db.stage_attachment(channel, creator, &file).unwrap();
    db.post_task_comment_with_uploads(channel, task, "Searchable comment", creator, &[upload])
        .unwrap();
    db.save_draft_for(channel, DraftTarget::Task(task), "Unsent draft")
        .unwrap();
    db.add_draft_attachments_for(channel, DraftTarget::Task(task), &[file])
        .unwrap();
    db.assign_task(channel, task, None, Some(reviewer)).unwrap();
    assert_eq!(db.pending_agent_wakes(Some(reviewer)).unwrap().len(), 1);
    assert_eq!(
        db.search_task_comments(channel, task, "searchable")
            .unwrap()
            .len(),
        1
    );
    let cli = |agent: &str, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_raft"))
            .env("RAFT_WORKSPACE", &path)
            .env("RAFT_AGENT", agent)
            .args(args)
            .output()
            .unwrap()
    };
    let by_link = cli("creator", &["task", "read", &copied_link]);
    assert!(by_link.status.success());
    assert!(String::from_utf8_lossy(&by_link.stdout).contains("Searchable comment"));
    assert!(
        !cli("reviewer", &["task", "delete", &target])
            .status
            .success()
    );
    assert!(
        !cli(
            "creator",
            &[
                "task",
                "delete",
                &target,
                "--expected-revision",
                &original.revision.to_string()
            ]
        )
        .status
        .success()
    );
    db.set_channel_archived(channel, true).unwrap();
    assert!(
        !cli("creator", &["task", "delete", &target])
            .status
            .success()
    );
    db.set_channel_archived(channel, false).unwrap();
    let result = cli("creator", &["task", "delete", &copied_link]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(db.tasks(channel).unwrap().is_empty());
    assert!(db.task_comments(channel, task).unwrap().is_empty());
    assert!(
        db.search_task_comments(channel, task, "searchable")
            .unwrap()
            .is_empty()
    );
    assert!(db.task_revision_history(channel, task).unwrap().is_empty());
    assert!(db.followed_tasks(reviewer).unwrap().is_empty());
    assert!(db.pending_agent_wakes(Some(reviewer)).unwrap().is_empty());
    assert!(db.drafts().unwrap().is_empty());
    assert!(db.attachment_bytes(upload).is_err());
    assert_eq!(
        db.message_at(channel, None, source).unwrap().unwrap().body,
        "Temporary task"
    );
    let next = db
        .create_task_from_message(channel, source, "New task on the original post")
        .unwrap();
    assert!(next > task);
    assert!(!cli("creator", &["task", "show", &target]).status.success());
    assert!(
        !cli("creator", &["task", "show", &copied_link])
            .status
            .success()
    );
}

#[test]
fn cli_task_handoffs_and_amendments_record_revisions() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workspace.sqlite3");
    let db = Workspace::open(&path).unwrap();
    let channel = db.channels().unwrap()[0].id;
    let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
    let qa = db.register_agent("qa", "QA").unwrap();
    db.save_agent_runtime(
        qa,
        &RuntimeConfig {
            program: "worker".into(),
            wake_on_assignment: true,
            ..Default::default()
        },
    )
    .unwrap();
    let task = db
        .create_task(channel, "Review draft\nOriginal criteria")
        .unwrap();
    let target = format!("#general:#{task}");
    let cli = |agent: &str, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_raft"))
            .env("RAFT_WORKSPACE", &path)
            .env("RAFT_AGENT", agent)
            .args(args)
            .output()
            .unwrap()
    };
    let run = |agent, args: &[&str]| {
        let result = cli(agent, args);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    assert!(run("reviewer", &["task", "show", &target]).contains("revision=1"));
    let amended = run(
        "reviewer",
        &[
            "task",
            "amend",
            &target,
            "--title",
            "Review final",
            "--description",
            "Check the final build",
        ],
    );
    assert!(amended.contains("revision=2") && amended.contains("Check the final build"));
    assert!(
        !cli("reviewer", &["task", "assign", &target, "@qa"])
            .status
            .success()
    );
    assert!(
        !cli(
            "reviewer",
            &[
                "task",
                "assign",
                &target,
                "@qa",
                "--reason",
                "Check signing",
                "--expected-revision",
                "1"
            ]
        )
        .status
        .success()
    );
    assert!(db.pending_agent_wakes(Some(qa)).unwrap().is_empty());
    let assigned = run(
        "reviewer",
        &[
            "task",
            "assign",
            &target,
            "@qa",
            "--reason",
            "Check signing",
            "--expected-revision",
            "2",
        ],
    );
    assert!(assigned.contains("revision=3") && assigned.contains("Check signing"));
    let wakes = db.pending_agent_wakes(Some(qa)).unwrap();
    assert_eq!(wakes[0].target, target);
    assert_eq!(wakes[0].kind, "assignment");
    assert!(run("qa", &["task", "read", &target]).contains("Handoff  Check signing"));
    assert!(
        !cli(
            "qa",
            &["task", "unassign", &target, "--expected-revision", "2"]
        )
        .status
        .success()
    );
    run(
        "qa",
        &["task", "unassign", &target, "--expected-revision", "3"],
    );
    assert!(db.pending_agent_wakes(Some(qa)).unwrap().is_empty());
    assert!(db.tasks(channel).unwrap()[0].assignment_reason.is_none());
    let updated = run(
        "reviewer",
        &["task", "amend", &target, "--clear-description"],
    );
    assert!(updated.contains("revision=5") && !updated.contains("Check the final build"));
    run(
        "reviewer",
        &[
            "task",
            "update",
            &target,
            "--status",
            "backlog",
            "--reason",
            "Waiting on release",
        ],
    );
    let history = run("reviewer", &["task", "history", &target]);
    for snapshot in [
        "revision=6",
        "Review draft",
        "Original criteria",
        "Check the final build",
        "Check signing",
        "Waiting on release",
    ] {
        assert!(history.contains(snapshot), "{snapshot}");
    }
    let direct = db.open_direct_conversation(reviewer).unwrap();
    let private_task = db.create_task(direct, "Private review").unwrap();
    let private_target = format!("dm:@reviewer:#{private_task}");
    assert!(
        !cli(
            "reviewer",
            &[
                "task",
                "assign",
                &private_target,
                "@qa",
                "--reason",
                "Review this"
            ]
        )
        .status
        .success()
    );
    assert!(db.tasks(direct).unwrap()[0].assignee.is_none());
}

#[test]
fn cli_inbox_dismiss_advances_only_selected_read_positions() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workspace.sqlite3");
    let db = Workspace::open(&path).unwrap();
    let channel = db.channels().unwrap()[0].id;
    let old = db.create_channel("old").unwrap();
    let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
    db.join_public_channel(old, reviewer).unwrap();
    let root = db.post_message(channel, None, "Root").unwrap();
    db.set_thread_followed(reviewer, channel, root, true)
        .unwrap();
    db.post_message(channel, Some(root), "Review this reply")
        .unwrap();
    let task = db.create_task(channel, "Review task").unwrap();
    db.set_task_followed(reviewer, channel, task, true).unwrap();
    db.post_task_comment(channel, task, "Review this comment")
        .unwrap();
    let old_message = db.post_message(old, None, "Old activity").unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE messages SET created_at = datetime('now', '-2 days') WHERE id = ?1",
            [old_message],
        )
        .unwrap();
    let reminder = db
        .schedule_reminder(
            reviewer,
            "Remember this",
            raft_rune::reminders::now() - 1,
            None,
            None,
        )
        .unwrap();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_raft"))
            .env("RAFT_WORKSPACE", &path)
            .env("RAFT_AGENT", "reviewer")
            .args(args)
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| {
        let response = cli(args);
        assert!(
            response.status.success(),
            "{}",
            String::from_utf8_lossy(&response.stderr)
        );
        String::from_utf8(response.stdout).unwrap()
    };
    let thread_ref = format!("#general:{root}");
    let task_ref = format!("#general:#{task}");
    let reminder_ref = format!("reminder:{reminder}");
    assert!(run(&["inbox", "check"]).contains("#old  1 unread"));
    assert!(
        !cli(&["inbox", "dismiss", "--target", &reminder_ref])
            .status
            .success()
    );
    let cutoff = chrono::DateTime::from_timestamp(raft_rune::reminders::now() - 90_000, 0)
        .unwrap()
        .to_rfc3339();
    assert!(run(&["inbox", "dismiss", "--before", &cutoff]).contains("Dismissed 1 Inbox item."));
    let check = run(&["inbox", "check"]);
    assert!(!check.contains("#old"));
    assert!(
        check.contains(&reminder_ref) && check.contains(&thread_ref) && check.contains(&task_ref)
    );
    run(&["inbox", "dismiss", "--target", &thread_ref]);
    run(&["inbox", "dismiss", "--target", &task_ref]);
    let check = run(&["inbox", "check"]);
    assert!(!check.contains(&thread_ref) && !check.contains(&task_ref));
    assert!(check.contains("#general  ") && check.contains(&reminder_ref));
    assert_eq!(db.messages(channel, Some(root)).unwrap().len(), 1);
    db.post_message(channel, Some(root), "New reply").unwrap();
    db.post_task_comment(channel, task, "New comment").unwrap();
    let check = run(&["inbox", "check"]);
    assert!(check.contains(&format!("{thread_ref}  1 unread")));
    assert!(check.contains(&format!("{task_ref}  1 unread")));

    let empty = db.create_channel("empty").unwrap();
    db.join_public_channel(empty, reviewer).unwrap();
    run(&["inbox", "mark-unread", "--target", "#empty"]);
    assert!(run(&["inbox", "check"]).contains("#empty  0 unread  marked unread"));
    let reopened = Workspace::open(&path).unwrap();
    assert!(
        reopened
            .unread_conversations(reviewer)
            .unwrap()
            .iter()
            .any(|entry| entry.channel_id == empty
                && entry.first_activity.is_none()
                && entry.manually_unread)
    );
    run(&["inbox", "read", "--target", "#empty"]);
    assert!(!run(&["inbox", "check"]).contains("#empty"));
    let newer = db.post_message(channel, None, "Later anchor").unwrap();
    assert!(
        !cli(&[
            "inbox",
            "mark-unread",
            "--target",
            &thread_ref,
            "--id",
            &newer.to_string()
        ])
        .status
        .success()
    );
    run(&[
        "inbox",
        "mark-unread",
        "--target",
        "#general",
        "--id",
        &newer.to_string(),
    ]);
    run(&[
        "inbox",
        "read",
        "--target",
        "#general",
        "--id",
        &root.to_string(),
    ]);
    let retained = reopened
        .unread_conversations(reviewer)
        .unwrap()
        .into_iter()
        .find(|entry| entry.channel_id == channel && entry.parent_id.is_none())
        .unwrap();
    assert_eq!(retained.first_activity, Some(newer));
    assert!(retained.manually_unread);
    run(&["inbox", "dismiss", "--target", "#general"]);
    assert!(!run(&["inbox", "check"]).contains("#general  "));
}

#[test]
fn cli_channel_mute_preserves_earlier_unread_and_agent_mentions() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workspace.sqlite3");
    let db = Workspace::open(&path).unwrap();
    let general = db.channels().unwrap()[0].id;
    let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
    let run = |args: &[&str]| {
        let response = Command::new(env!("CARGO_BIN_EXE_raft"))
            .env("RAFT_WORKSPACE", &path)
            .env("RAFT_AGENT", "reviewer")
            .args(args)
            .output()
            .unwrap();
        assert!(
            response.status.success(),
            "{}",
            String::from_utf8_lossy(&response.stderr)
        );
        String::from_utf8(response.stdout).unwrap()
    };
    db.post_message(general, None, "Earlier post").unwrap();
    run(&["channel", "mute", "--target", "#general"]);
    db.post_message(general, None, "New ordinary post").unwrap();
    run(&["channel", "mute", "#general"]);
    assert!(run(&["channel", "list"]).contains("#general (muted)"));
    assert_eq!(run(&["inbox", "check"]).trim(), "#general  1 unread");
    let mention = db
        .post_message(general, None, "Action for @reviewer")
        .unwrap();
    assert_eq!(
        run(&["inbox", "check"]).trim(),
        "#general  1 unread  mention"
    );
    assert!(
        db.muted_channels(db.local_member().unwrap().id)
            .unwrap()
            .is_empty()
    );
    assert!(db.muted_channels(reviewer).unwrap().contains(&general));
    run(&["channel", "unmute", "#general"]);
    assert_eq!(run(&["inbox", "check"]).trim(), "#general  3 unread");

    let other = db.register_agent("other", "Other").unwrap();
    let private = db.open_direct_conversation(other).unwrap();
    db.post_message(private, None, "Private reference to @reviewer")
        .unwrap();
    db.post_message(general, None, "Code sample `@reviewer`")
        .unwrap();
    db.post_message_as(general, None, "Self reference @reviewer", reviewer)
        .unwrap();
    let task = db.create_task(general, "Review the proposal").unwrap();
    let task_ref = format!("#general:#{task}");
    let comment = db
        .post_task_comment_as(general, task, "Task action for @REVIEWER", other)
        .unwrap();
    assert!(db.followed_tasks(reviewer).unwrap().is_empty());
    let mentions = run(&["inbox", "check", "--view", "mentions"]);
    assert!(mentions.contains(&format!("#general  message={mention}  unread")));
    assert!(mentions.contains(&format!("{task_ref}  comment={comment}  unread")));
    assert!(!mentions.contains("Private reference"));
    assert!(!mentions.contains("Code sample"));
    assert!(!mentions.contains("Self reference"));
    run(&[
        "inbox",
        "read",
        "--target",
        "#general",
        "--id",
        &mention.to_string(),
    ]);
    run(&["task", "read", &task_ref, "--id", &comment.to_string()]);
    let read_mentions = run(&["inbox", "check", "--view", "mentions"]);
    assert!(read_mentions.contains(&format!("#general  message={mention}  read")));
    assert!(read_mentions.contains(&format!("{task_ref}  comment={comment}  read")));
    assert!(db.followed_tasks(reviewer).unwrap().is_empty());
}

#[test]
fn cli_uploads_keep_their_ids_and_respect_conversation_access() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workspace.sqlite3");
    let db = Workspace::open(&path).unwrap();
    let general = db.channels().unwrap()[0].id;
    db.create_channel("design").unwrap();
    let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
    db.register_agent("other", "Other").unwrap();
    let input = dir.path().join("brief.txt");
    let binary = dir.path().join("sample.bin");
    let output = dir.path().join("exported.bin");
    std::fs::write(&input, b"Review notes").unwrap();
    std::fs::write(&binary, [0, 255, 128, 1]).unwrap();
    let cli = |agent: &str, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_raft"))
            .env("RAFT_WORKSPACE", &path)
            .env("RAFT_AGENT", agent)
            .args(args)
            .output()
            .unwrap()
    };
    let run = |agent, args: &[&str]| {
        let response = cli(agent, args);
        assert!(
            response.status.success(),
            "{}",
            String::from_utf8_lossy(&response.stderr)
        );
        String::from_utf8(response.stdout).unwrap()
    };
    let upload = |target, path: &std::path::Path| {
        run(
            "reviewer",
            &[
                "attachment",
                "upload",
                "--path",
                path.to_str().unwrap(),
                "--target",
                target,
            ],
        )
        .lines()
        .next()
        .unwrap()
        .strip_prefix("Attachment ID: ")
        .unwrap()
        .to_owned()
    };
    let first = upload("#general", &input);
    let second = upload("#general", &binary);
    assert!(db.channel_files(general).unwrap().is_empty());
    let failed = cli(
        "reviewer",
        &[
            "message",
            "send",
            "--target",
            "#general",
            "--attachment-id",
            &first,
            "--attachment-id",
            "90000",
        ],
    );
    assert!(!failed.status.success());
    assert!(db.messages(general, None).unwrap().is_empty());
    assert!(
        !cli(
            "reviewer",
            &[
                "message",
                "send",
                "--target",
                "#design",
                "--attachment-id",
                &first
            ]
        )
        .status
        .success()
    );
    assert!(
        !cli(
            "other",
            &[
                "message",
                "send",
                "--target",
                "#general",
                "--attachment-id",
                &first
            ]
        )
        .status
        .success()
    );
    let posted = run(
        "reviewer",
        &[
            "message",
            "send",
            "--target",
            "#general",
            "--attachment-id",
            &first,
            "--attachment-id",
            &second,
        ],
    );
    let posted = posted.trim();
    let message = db.messages(general, None).unwrap().pop().unwrap();
    assert_eq!(message.author.id, reviewer);
    assert_eq!(message.id.to_string(), posted);
    assert_eq!(message.body, "brief.txt, sample.bin");
    assert_eq!(message.attachments[0].id.to_string(), first);
    assert_eq!(message.attachments[1].id.to_string(), second);
    assert_eq!(db.channel_files(general).unwrap().len(), 2);
    let read = run(
        "other",
        &["message", "read", "--target", "#general", "--id", posted],
    );
    assert!(read.contains(&format!("Attachment {second}  sample.bin")));
    let out = output.to_str().unwrap();
    run("other", &["attachment", "view", &second, "--output", out]);
    assert_eq!(std::fs::read(&output).unwrap(), [0, 255, 128, 1]);
    assert!(
        !cli("other", &["attachment", "view", &first, "--output", out])
            .status
            .success()
    );
    assert_eq!(std::fs::read(&output).unwrap(), [0, 255, 128, 1]);
    assert!(
        !cli(
            "reviewer",
            &[
                "message",
                "send",
                "--target",
                "#general",
                "--attachment-id",
                &first
            ]
        )
        .status
        .success()
    );

    let private = upload("dm:@reviewer", &input);
    let private_out = dir.path().join("private.txt");
    let private_out = private_out.to_str().unwrap();
    assert!(
        !cli(
            "other",
            &["attachment", "view", &private, "--output", private_out]
        )
        .status
        .success()
    );
    run(
        "reviewer",
        &[
            "message",
            "send",
            "--target",
            "dm:@reviewer",
            "--attachment-id",
            &private,
        ],
    );
    assert!(
        !cli(
            "other",
            &["attachment", "view", &private, "--output", private_out]
        )
        .status
        .success()
    );
    run(
        "reviewer",
        &[
            "attachment",
            "view",
            "--id",
            &private,
            "--output",
            private_out,
        ],
    );
    assert_eq!(std::fs::read(private_out).unwrap(), b"Review notes");

    let direct_channel = db.open_direct_conversation(reviewer).unwrap();
    let task = db
        .create_task(direct_channel, "Review the private report")
        .unwrap();
    let task_ref = format!("dm:@reviewer:#{task}");
    let task_file = upload(&task_ref, &binary);
    assert!(
        !cli(
            "other",
            &["task", "reply", &task_ref, "--attachment-id", &task_file]
        )
        .status
        .success()
    );
    assert!(db.task_comments(direct_channel, task).unwrap().is_empty());
    let comment = run(
        "reviewer",
        &["task", "reply", &task_ref, "--attachment-id", &task_file],
    );
    let rows = db.task_comments(direct_channel, task).unwrap();
    assert_eq!(rows[0].id.to_string(), comment.trim());
    assert_eq!(rows[0].body, "sample.bin");
    assert_eq!(rows[0].attachments[0].id.to_string(), task_file);
    let read = run(
        "reviewer",
        &["task", "read", &task_ref, "--id", comment.trim()],
    );
    assert!(read.contains(&format!("Attachment {task_file}  sample.bin")));
    assert!(
        !cli("other", &["artifact", "save", &task_file])
            .status
            .success()
    );
    let saved = run("reviewer", &["artifact", "save", &task_file]);
    let artifact = saved
        .split_whitespace()
        .find(|word| word.starts_with("artifact:"))
        .unwrap();
    let same = run("reviewer", &["artifact", "save", &task_file]);
    assert!(same.contains("Already saved"));
    assert!(same.contains(artifact));
    let artifact_read = run("reviewer", &["artifact", "read", artifact]);
    assert!(artifact_read.contains(&format!("source={task_ref}  comment-id={}", comment.trim())));
    assert!(artifact_read.contains("sample.bin"));
    assert!(
        !cli("other", &["artifact", "read", artifact])
            .status
            .success()
    );
    assert!(
        run(
            "reviewer",
            &["artifact", "move", artifact, "--to", "server"]
        )
        .contains("Workspace")
    );
    let shared = run("other", &["artifact", "read", artifact]);
    assert!(shared.contains("sample.bin"));
    assert!(!shared.contains("source="));
    assert!(
        !cli("other", &["artifact", "delete", artifact])
            .status
            .success()
    );
    run("reviewer", &["artifact", "delete", artifact]);
    assert!(
        !cli("reviewer", &["artifact", "read", artifact])
            .status
            .success()
    );

    let search = run(
        "reviewer",
        &["task", "search", &task_ref, "--query", "sample"],
    );
    assert!(search.contains(&format!("Attachment {task_file}  sample.bin")));
    let task_output = dir.path().join("task.bin");
    let view = [
        "attachment",
        "view",
        &task_file,
        "--output",
        task_output.to_str().unwrap(),
    ];
    assert!(!cli("other", &view).status.success());
    run("reviewer", &view);
    assert_eq!(std::fs::read(task_output).unwrap(), [0, 255, 128, 1]);
}

#[test]
fn cli_and_desktop_storage_share_posts_replies_and_search() {
    let path = std::env::temp_dir().join(format!(
        "raft-cli-{}-{}.sqlite3",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let db = Workspace::open(&path).unwrap();
    let channel = db.channels().unwrap()[0].id;
    db.rename_local_member("Morgan").unwrap();
    db.save_draft(channel, None, "Command line post").unwrap();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_raft"))
            .env_remove("RAFT_AGENT")
            .env("RAFT_WORKSPACE", &path)
            .args(args)
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| {
        let output = cli(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(run(&["channel", "list"]).trim(), "#general");
    let root = run(&[
        "message",
        "send",
        "--target",
        "#general",
        "--text",
        "Command line post",
    ]);
    let root = root.trim().parse::<i64>().unwrap();
    assert_eq!(db.messages(channel, None).unwrap()[0].id, root);
    assert_eq!(db.drafts().unwrap()[0].body, "Command line post");
    let target = format!("#general:{root}");
    assert!(run(&["thread", "list"]).is_empty());
    run(&["thread", "follow", "--target", &target]);
    assert!(run(&["thread", "list"]).contains(&format!("{target}  manual")));
    run(&["thread", "unfollow", "--target", &target]);
    assert!(run(&["thread", "list"]).is_empty());
    let mut send = Command::new(env!("CARGO_BIN_EXE_raft"))
        .env("RAFT_WORKSPACE", &path)
        .args(["message", "send", "--target", &target])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    send.stdin.take().unwrap().write_all(b"Follow up").unwrap();
    assert!(send.wait_with_output().unwrap().status.success());
    assert!(run(&["thread", "list"]).contains(&format!("{target}  replied")));
    let thread = run(&["message", "read", "--target", &target]);
    let thread_hits = run(&[
        "message",
        "search",
        "--target",
        &target,
        "--query",
        "Follow up",
    ]);
    assert!(thread_hits.contains("Follow up"));
    assert!(thread_hits.contains(&target));
    let reply_id = db.messages(channel, Some(root)).unwrap()[0].id.to_string();
    assert!(
        run(&["message", "read", "--target", &target, "--id", &reply_id]).contains("Follow up")
    );
    assert!(
        !cli(&["message", "read", "--target", "#general", "--id", &reply_id])
            .status
            .success()
    );
    assert!(thread.contains("Morgan") && thread.contains("Follow up"));
    assert!(run(&["message", "search", "--query", "Follow up"]).contains(&target));
    let task_ref = run(&[
        "task",
        "create",
        "--target",
        "#general",
        "--title",
        "Publish notes",
        "--message-id",
        &root.to_string(),
    ]);
    let task_ref = task_ref.trim();
    let task = db.tasks(channel).unwrap().pop().unwrap();
    assert_eq!(task.source_message_id, Some(root));
    run(&["task", "claim", task_ref]);
    assert!(run(&["task", "list", "--mine", "--status", "todo"]).contains("Morgan"));
    run(&[
        "task",
        "update",
        task_ref,
        "--status",
        "backlog",
        "--reason",
        "Waiting for review",
    ]);
    assert_eq!(
        db.task_status_history(channel, task.id).unwrap()[0]
            .reason
            .as_deref(),
        Some("Waiting for review")
    );
    assert!(run(&["task", "list", "--mine"]).trim().is_empty());
    let original_comment = run(&["task", "reply", task_ref, "--text", "Draft uploaded"]);
    assert!(run(&["task", "read", task_ref]).contains("Draft uploaded"));
    run(&["task", "unclaim", task_ref]);
    assert!(db.tasks(channel).unwrap()[0].assignee.is_none());
    run(&[
        "agent", "register", "--handle", "reviewer", "--name", "Reviewer",
    ]);
    assert!(run(&["agent", "list"]).contains("@reviewer  Reviewer"));
    assert!(
        !cli(&[
            "agent",
            "register",
            "--handle",
            "reviewer",
            "--name",
            "Duplicate"
        ])
        .status
        .success()
    );
    let agent = db.agent_member("reviewer").unwrap();
    let scheduled = run(&[
        "reminder",
        "schedule",
        "--title",
        "Check the reviewer work",
        "--delay-seconds",
        "60",
        "--channel",
        "#general",
        "--message-id",
        &root.to_string(),
        "--as-agent",
        "reviewer",
    ]);
    let reminder_id: i64 = scheduled
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(!run(&["reminder", "list"]).contains("Check the reviewer work"));
    assert!(scheduled.contains("scheduled"));
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE reminders SET due_at = 1 WHERE id = ?1",
            [reminder_id],
        )
        .unwrap();
    let reminder_id_str = reminder_id.to_string();
    let fired = run(&["inbox", "check", "--as-agent", "reviewer"]);
    assert!(fired.contains(&format!("reminder:{reminder_id}")));
    let shown = run(&[
        "reminder",
        "show",
        "--id",
        &format!("reminder:{reminder_id}"),
        "--as-agent",
        "reviewer",
    ]);
    assert!(shown.contains(&format!("source=#general  message-id={root}")));
    let revision = db
        .reminder(agent.id, reminder_id)
        .unwrap()
        .revision
        .to_string();
    assert!(
        run(&[
            "reminder",
            "snooze",
            "--id",
            &reminder_id_str,
            "--by",
            "10m",
            "--as-agent",
            "reviewer"
        ])
        .contains("scheduled")
    );
    assert!(
        !run(&["inbox", "check", "--as-agent", "reviewer"])
            .contains(&format!("reminder:{reminder_id}"))
    );
    assert!(
        !cli(&[
            "reminder",
            "ack",
            "--id",
            &reminder_id_str,
            "--revision",
            &revision,
            "--as-agent",
            "reviewer"
        ])
        .status
        .success()
    );
    let recurring = run(&[
        "reminder",
        "schedule",
        "--title",
        "Recurring review",
        "--repeat",
        "every:30m",
        "--as-agent",
        "reviewer",
    ]);
    let recurring_id = recurring.split_whitespace().next().unwrap();
    let id: i64 = recurring_id.parse().unwrap();
    assert!(recurring.contains("repeats every 30 min"));
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE reminders SET due_at = ?2 WHERE id = ?1",
            rusqlite::params![id, raft_rune::reminders::now() - 1],
        )
        .unwrap();
    assert!(
        run(&["inbox", "check", "--as-agent", "reviewer"])
            .contains(&format!("reminder:{recurring_id}"))
    );
    let fired = db.reminder(agent.id, id).unwrap();
    let revision = fired.pending_revision.unwrap().to_string();
    let edited = run(&[
        "reminder",
        "update",
        "--id",
        recurring_id,
        "--title",
        "Updated review",
        "--cadence",
        "every:90s",
        "--in",
        "10m",
        "--revision",
        &revision,
        "--as-agent",
        "reviewer",
    ]);
    assert!(edited.contains("Updated review"));
    assert!(edited.contains(&format!("pending-revision={revision}")));
    let edited_due = db.reminder(agent.id, id).unwrap().due_at;
    assert!(edited_due < fired.due_at);
    assert!(
        run(&["inbox", "check", "--as-agent", "reviewer"])
            .contains(&format!("revision={revision}"))
    );
    assert!(
        !cli(&[
            "reminder",
            "update",
            "--id",
            recurring_id,
            "--title",
            "Stale edit",
            "--revision",
            &revision,
            "--as-agent",
            "reviewer"
        ])
        .status
        .success()
    );
    assert!(
        run(&[
            "reminder",
            "ack",
            "--id",
            recurring_id,
            "--revision",
            &revision,
            "--as-agent",
            "reviewer"
        ])
        .contains("scheduled")
    );
    assert!(
        !run(&["inbox", "check", "--as-agent", "reviewer"])
            .contains(&format!("reminder:{recurring_id}"))
    );
    let once = run(&[
        "reminder",
        "update",
        "--id",
        recurring_id,
        "--cadence",
        "none",
        "--as-agent",
        "reviewer",
    ]);
    assert!(!once.contains("repeats"));
    let reminder = db.reminder(agent.id, id).unwrap();
    assert_eq!(reminder.due_at, edited_due);
    assert!(reminder.repeat.is_none());
    let calendar = run(&[
        "reminder",
        "schedule",
        "--title",
        "Calendar review",
        "--repeat",
        "weekly:mon,fri@09:00",
        "--tz",
        "Europe/Berlin",
        "--as-agent",
        "reviewer",
    ]);
    assert!(calendar.contains("repeats weekly mon,fri at 09:00 Europe/Berlin"));
    let calendar_id = calendar.split_whitespace().next().unwrap();
    let calendar_row_id = calendar_id.parse::<i64>().unwrap();
    let missed_due = raft_rune::reminders::now() - 30 * 86_400;
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE reminders SET due_at = ?2 WHERE id = ?1",
            rusqlite::params![calendar_row_id, missed_due],
        )
        .unwrap();
    assert!(
        run(&["inbox", "check", "--as-agent", "reviewer"])
            .contains(&format!("reminder:{calendar_id}"))
    );
    let fired_calendar = db.reminder(agent.id, calendar_row_id).unwrap();
    let pending = fired_calendar.pending_at.unwrap();
    assert!(pending > missed_due);
    let repeat = fired_calendar.repeat.as_ref().unwrap();
    assert_eq!(repeat.next_after(pending), Some(fired_calendar.due_at));
    let local = chrono::DateTime::from_timestamp(pending, 0)
        .unwrap()
        .with_timezone(&chrono_tz::Europe::Berlin);
    use chrono::{Datelike, Timelike, Weekday};
    assert!(matches!(local.weekday(), Weekday::Mon | Weekday::Fri));
    assert_eq!((local.hour(), local.minute()), (9, 0));
    assert!(
        run(&[
            "reminder",
            "ack",
            "--id",
            calendar_id,
            "--revision",
            &fired_calendar.revision.to_string(),
            "--as-agent",
            "reviewer",
        ])
        .contains("scheduled")
    );
    let acknowledged = db.reminder(agent.id, calendar_row_id).unwrap();
    assert_eq!(acknowledged.pending_at, None);
    assert_eq!(acknowledged.due_at, fired_calendar.due_at);
    assert!(run(&["task", "list", "--following", "--as-agent", "reviewer"]).is_empty());
    run(&["task", "claim", task_ref, "--as-agent", "reviewer"]);
    assert!(run(&["task", "list", "--following", "--as-agent", "reviewer"]).contains("0 unread"));
    run(&[
        "task",
        "reply",
        task_ref,
        "--text",
        "Could you review this?",
    ]);
    let agent_inbox = run(&["inbox", "check", "--as-agent", "reviewer"]);
    assert!(agent_inbox.contains(&format!("{task_ref}  1 unread")));
    let hits = run(&[
        "task",
        "search",
        task_ref,
        "--query",
        "review this",
        "--as-agent",
        "reviewer",
    ]);
    assert!(hits.contains("Could you review this?"));
    assert!(!hits.contains("Draft uploaded"));
    assert!(
        run(&["inbox", "check", "--as-agent", "reviewer"])
            .contains(&format!("{task_ref}  1 unread"))
    );
    assert!(
        run(&["task", "read", task_ref, "--as-agent", "reviewer"])
            .contains("Could you review this?")
    );
    assert!(!run(&["inbox", "check", "--as-agent", "reviewer"]).contains(task_ref));
    let exact = run(&["task", "read", task_ref, "--id", original_comment.trim()]);
    assert!(exact.contains("Draft uploaded"));
    assert!(!exact.contains("Could you review this?"));
    run(&["task", "unfollow", task_ref, "--as-agent", "reviewer"]);
    run(&[
        "task",
        "reply",
        task_ref,
        "--text",
        "@reviewer this needs another look",
    ]);
    assert!(
        run(&["inbox", "check", "--as-agent", "reviewer"])
            .contains(&format!("{task_ref}  1 unread"))
    );
    assert_eq!(
        db.tasks(channel).unwrap()[0].assignee.as_ref().unwrap().id,
        agent.id
    );
    assert!(
        run(&[
            "task",
            "list",
            "--mine",
            "--as-agent",
            "reviewer",
            "--status",
            "all"
        ])
        .contains("Publish notes")
    );
    assert!(!cli(&["task", "claim", task_ref]).status.success());
    assert!(!cli(&["task", "unclaim", task_ref]).status.success());
    assert!(
        !db.assign_task(channel, task.id, None, Some(db.local_member().unwrap().id))
            .unwrap()
    );
    run(&["task", "unclaim", task_ref, "--as-agent", "reviewer"]);
    let agent_post = run(&[
        "message",
        "send",
        "--target",
        "#general",
        "--as-agent",
        "reviewer",
        "--text",
        "Agent post",
    ])
    .trim()
    .parse::<i64>()
    .unwrap();
    let post = db
        .messages(channel, None)
        .unwrap()
        .into_iter()
        .find(|post| post.id == agent_post)
        .unwrap();
    assert_eq!(post.author.id, agent.id);
    assert!(
        !db.edit_message(channel, agent_post, "Agent post", "Overwritten")
            .unwrap()
    );
    db.delete_message(channel, agent_post).unwrap();
    assert_eq!(
        db.messages(channel, None).unwrap().last().unwrap().body,
        "Agent post"
    );
    run(&[
        "task",
        "reply",
        task_ref,
        "--as-agent",
        "reviewer",
        "--text",
        "Agent review",
    ]);
    assert_eq!(
        db.task_comments(channel, task.id)
            .unwrap()
            .last()
            .unwrap()
            .author,
        "Reviewer"
    );
    assert!(
        !cli(&[
            "message",
            "send",
            "--target",
            "#general",
            "--as-agent",
            "missing",
            "--text",
            "Invalid"
        ])
        .status
        .success()
    );
    let dm = "dm:@reviewer";
    run(&[
        "message",
        "send",
        "--target",
        dm,
        "--text",
        "Private review request",
    ]);
    run(&[
        "message",
        "send",
        "--target",
        dm,
        "--as-agent",
        "reviewer",
        "--text",
        "Private review reply",
    ]);
    let root = run(&["message", "send", "--target", dm, "--text", "Follow-up"]);
    let thread = format!("{dm}:{}", root.trim());
    run(&[
        "message",
        "send",
        "--target",
        &thread,
        "--text",
        "Thread reply",
    ]);
    let reviewer_inbox = run(&["inbox", "check", "--as-agent", "reviewer"]);
    assert!(reviewer_inbox.contains(&format!("{dm}  2 unread")));
    assert!(reviewer_inbox.contains(&format!("{thread}  1 unread")));
    assert!(
        run(&["inbox", "read", "--target", dm, "--as-agent", "reviewer"])
            .contains("Private review request")
    );
    let reviewer_inbox = run(&["inbox", "check", "--as-agent", "reviewer"]);
    assert!(!reviewer_inbox.contains(&format!("{dm}  ")));
    assert!(reviewer_inbox.contains(&thread));
    assert!(run(&["inbox", "check"]).contains(&format!("{dm}  1 unread")));
    assert!(run(&["message", "read", "--target", dm]).contains("Private review reply"));
    assert!(!run(&["inbox", "check"]).contains(dm));
    assert!(!run(&["message", "read", "--target", "#general"]).contains("Private review"));
    let direct = db
        .channels()
        .unwrap()
        .into_iter()
        .find(|channel| channel.reference() == dm)
        .unwrap();
    assert_eq!(db.open_direct_conversation(agent.id).unwrap(), direct.id);
    run(&[
        "agent",
        "register",
        "--handle",
        "other",
        "--name",
        "Other agent",
    ]);
    assert!(!run(&["inbox", "check", "--as-agent", "other"]).contains(dm));
    let private_task = run(&["task", "create", "--target", dm, "--title", "Private task"]);
    assert!(
        !cli(&["task", "follow", private_task.trim(), "--as-agent", "other"])
            .status
            .success()
    );
    assert!(!run(&["task", "list", "--following", "--as-agent", "other"]).contains("Private task"));
    assert!(
        !cli(&[
            "thread",
            "follow",
            "--target",
            &thread,
            "--as-agent",
            "other"
        ])
        .status
        .success()
    );
    assert!(
        !cli(&["inbox", "read", "--target", dm, "--as-agent", "other"])
            .status
            .success()
    );
    assert!(
        !cli(&[
            "message",
            "send",
            "--target",
            dm,
            "--as-agent",
            "other",
            "--text",
            "Blocked"
        ])
        .status
        .success()
    );
    let public_search = run(&[
        "message",
        "send",
        "--target",
        "#general",
        "--as-agent",
        "reviewer",
        "--text",
        "Visible keyword",
    ]);
    run(&[
        "message",
        "send",
        "--target",
        dm,
        "--as-agent",
        "reviewer",
        "--text",
        "Hidden keyword",
    ]);
    let search = run(&[
        "message",
        "search",
        "--query",
        "keyword",
        "--sender",
        "@reviewer",
        "--sort",
        "recent",
        "--limit",
        "1",
        "--as-agent",
        "other",
    ]);
    assert!(search.contains(&format!("#general  {}", public_search.trim())));
    assert!(!search.contains("Hidden keyword"));
    assert!(
        run(&["message", "search", "--sender", "reviewer", "--limit", "1"])
            .contains("Hidden keyword")
    );
    let dated = db
        .post_message(channel, None, "Calendar boundary example")
        .unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE messages SET created_at = '2026-08-10 00:00:00' WHERE id = ?1",
            [dated],
        )
        .unwrap();
    assert!(
        run(&[
            "message",
            "search",
            "--after",
            "2026-08-10T02:00:00+02:00",
            "--before",
            "2026-08-10T00:00:00.5Z"
        ])
        .contains("Calendar boundary example")
    );
    assert!(
        !run(&[
            "message",
            "search",
            "--after",
            "2026-08-10T00:00:00.5Z",
            "--before",
            "2026-08-11"
        ])
        .contains("Calendar boundary example")
    );
    let earlier = db
        .post_message(channel, None, "Paged delivery earlier")
        .unwrap();
    let latest = db
        .post_message(channel, None, "Paged delivery latest")
        .unwrap();
    let first = run(&[
        "message",
        "search",
        "--target",
        "#general",
        "--query",
        "Paged delivery",
        "--sort",
        "recent",
        "--limit",
        "1",
    ]);
    assert!(first.contains("Paged delivery latest"));
    let cursor = first
        .lines()
        .find_map(|line| line.strip_prefix("nextCursor="))
        .unwrap();
    let offset = run(&[
        "message",
        "search",
        "--target",
        "#general",
        "--query",
        "Paged delivery",
        "--sort",
        "recent",
        "--limit",
        "1",
        "--offset",
        "1",
    ]);
    assert!(offset.contains("Paged delivery earlier"));
    db.delete_message(channel, latest).unwrap();
    db.post_message(channel, None, "Paged delivery newer")
        .unwrap();
    let next = run(&[
        "message",
        "search",
        "--target",
        "#general",
        "--query",
        "Paged delivery",
        "--sort",
        "recent",
        "--limit",
        "1",
        "--cursor",
        cursor,
    ]);
    assert!(next.contains(&format!("#general  {earlier}")));
    assert!(!next.contains("newer"));
    assert!(!next.contains("nextCursor="));
    db.set_channel_archived(channel, true).unwrap();
    assert!(
        !cli(&["task", "reply", task_ref, "--text", "Blocked"])
            .status
            .success()
    );
    assert!(
        !cli(&[
            "message", "send", "--target", "#general", "--text", "Blocked"
        ])
        .status
        .success()
    );
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn agent_run_passes_identity_and_workspace_to_a_local_process() {
    let path = std::env::temp_dir().join(format!(
        "raft-agent-{}-{}.sqlite3",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let db = Workspace::open(&path).unwrap();
    let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
    let other = db.register_agent("other", "Other agent").unwrap();
    let private = db.open_direct_conversation(other).unwrap();
    db.post_message(private, None, "A private message").unwrap();
    let executable = env!("CARGO_BIN_EXE_raft");
    let launch = |args: &[&str]| {
        Command::new(executable)
            .current_dir(path.parent().unwrap())
            .env("RAFT_WORKSPACE", path.file_name().unwrap())
            .env_remove("RAFT_AGENT")
            .args([
                "agent",
                "run",
                "--handle",
                "reviewer",
                "--cwd",
                env!("CARGO_MANIFEST_DIR"),
                "--",
                executable,
            ])
            .args(args)
            .output()
            .unwrap()
    };
    let post = launch(&[
        "message",
        "send",
        "--target",
        "#general",
        "--text",
        "From the runtime",
    ]);
    assert!(
        post.status.success(),
        "{}",
        String::from_utf8_lossy(&post.stderr)
    );
    let general = db
        .channels()
        .unwrap()
        .into_iter()
        .find(|c| c.name == "general")
        .unwrap()
        .id;
    let posts = db.messages(general, None).unwrap();
    assert_eq!(posts[0].author.id, reviewer);
    assert_eq!(posts[0].body, "From the runtime");

    let task = launch(&[
        "task",
        "create",
        "--target",
        "#general",
        "--title",
        "Review report",
    ]);
    assert!(
        task.status.success(),
        "{}",
        String::from_utf8_lossy(&task.stderr)
    );
    assert_eq!(db.tasks(general).unwrap()[0].created_by, reviewer);

    let search = launch(&["message", "search", "--query", "private"]);
    assert!(search.status.success());
    assert!(search.stdout.is_empty());
    let refused = launch(&["message", "read", "--target", "dm:@other"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(refused.stdout.is_empty());
    let updated = launch(&[
        "profile",
        "update",
        "--display-name",
        "Release reviewer",
        "--description",
        "Verifies releases",
    ]);
    assert!(
        updated.status.success(),
        "{}",
        String::from_utf8_lossy(&updated.stderr)
    );
    let profile = launch(&["profile", "show"]);
    let view = String::from_utf8(profile.stdout).unwrap();
    assert!(profile.status.success());
    assert!(view.contains("@reviewer  Release reviewer"));
    assert!(view.contains("Verifies releases"));
    let duplicate = launch(&[
        "agent",
        "register",
        "--handle",
        "reviewer",
        "--name",
        "Duplicate",
    ]);
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("already uses that handle"));
    assert_eq!(
        db.messages(general, None).unwrap()[0].author.display_name,
        "Release reviewer"
    );

    db.save_agent_runtime(
        reviewer,
        &RuntimeConfig {
            program: executable.into(),
            arguments: "message\nsend\n--target\n#general\n--text\nFrom a desktop worker".into(),
            directory: env!("CARGO_MANIFEST_DIR").into(),
            ..RuntimeConfig::default()
        },
    )
    .unwrap();
    drop(db);
    let db = Workspace::open(&path).unwrap();
    let config = db.agent_runtime_config(reviewer).unwrap().unwrap();
    let cli = std::path::Path::new(executable);
    let mut worker = WorkerLease::reserve(&path, reviewer)
        .unwrap()
        .start(&config, &path, "reviewer", cli, None)
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        if let Some(status) = worker.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "worker failed to finish"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert!(status.success());
    drop(worker);
    let log = log_path(&path, reviewer);
    let output = std::fs::read_to_string(&log).unwrap();
    let id: i64 = output.trim().parse().unwrap();
    let posts = db.messages(general, None).unwrap();
    let post = posts.iter().find(|post| post.id == id).unwrap();
    assert_eq!(post.author.id, reviewer);
    assert_eq!(post.body, "From a desktop worker");

    let (program, arguments) = if cfg!(windows) {
        (
            "powershell.exe",
            "-NoProfile\n-NonInteractive\n-Command\nStart-Sleep -Seconds 20",
        )
    } else {
        ("sleep", "20")
    };
    let config = RuntimeConfig {
        program: program.into(),
        arguments: arguments.into(),
        directory: String::new(),
        ..RuntimeConfig::default()
    };
    let mut worker = WorkerLease::reserve(&path, reviewer)
        .unwrap()
        .start(&config, &path, "reviewer", cli, None)
        .unwrap();
    assert!(worker.try_wait().unwrap().is_none());
    match WorkerLease::reserve(&path, reviewer) {
        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock),
        Ok(_) => panic!("a duplicate worker was launched"),
    }
    worker.stop().unwrap();
    assert!(worker.try_wait().unwrap().is_some());
    drop(worker);
    drop(db);
    std::fs::remove_file(&log).unwrap();
    std::fs::remove_file(log.with_added_extension("lock")).unwrap();
    std::fs::remove_file(path).unwrap();
}
#[test]
fn cli_artifact_comments_and_reviews_can_target_csv_rows() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("workspace.sqlite3");
    let source = directory.path().join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(
        source.join("table.csv"),
        b"Label,Value\r\nFirst,\"a,b\"\r\nSecond,\"c\nd\"\r\n",
    )
    .unwrap();
    let cli = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_raft"));
        command
            .env("RAFT_WORKSPACE", &workspace)
            .env_remove("RAFT_AGENT");
        command
    };
    let output_text = |output: std::process::Output| {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let published = output_text(
        cli()
            .args([
                "artifact",
                "push",
                source.to_str().unwrap(),
                "--target",
                "#general",
                "--title",
                "Table",
            ])
            .output()
            .unwrap(),
    );
    let id = published
        .split_whitespace()
        .find(|word| word.starts_with("artifact:"))
        .unwrap();
    let comment = output_text(
        cli()
            .args([
                "artifact",
                "comment",
                id,
                "--path",
                "table.csv",
                "--rows",
                "2",
                "--text",
                "Check this row",
            ])
            .output()
            .unwrap(),
    );
    assert!(comment.contains("Posted comment="));
    let invalid = cli()
        .args([
            "artifact",
            "comment",
            id,
            "--path",
            "table.csv",
            "--rows",
            "3",
            "--text",
            "No such row",
        ])
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    let mut review = cli()
        .args(["artifact", "review", id])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    review.stdin.take().unwrap().write_all(
        br#"{"comments":[{"path":"table.csv","body":"Check both rows","anchor":{"type":"csv-rows","data":{"start":1,"end":2}}}]}"#,
    ).unwrap();
    output_text(review.wait_with_output().unwrap());
    let comments = output_text(cli().args(["artifact", "comments", id]).output().unwrap());
    assert!(comments.contains("rows=2"));
    assert!(comments.contains("rows=1-2"));
    assert!(comments.contains("  | First, a,b"));
    assert!(comments.contains("  | Second, c ⏎ d"));
}

#[test]
fn agent_artifact_writes_hold_for_unread_changes_and_retry_atomically() {
    use raft_rune::artifacts::{
        ArtifactFeedback, ArtifactFileData, ArtifactPublication, ArtifactTarget,
    };

    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("workspace.sqlite3");
    let db = Workspace::open(&path).unwrap();
    let channel = db.channels().unwrap()[0].id;
    let owner = db.local_member().unwrap().id;
    let editor = db.register_agent("editor", "Editor").unwrap();
    let file = |path: &str, bytes: &str| ArtifactFileData {
        path: path.into(),
        bytes: bytes.as_bytes().to_vec(),
    };
    let publish = |member, target, files: &[ArtifactFileData]| {
        db.publish_artifact(
            member,
            ArtifactPublication {
                target,
                title: Some("Report"),
                description: None,
                entry: Some("report.md"),
                note: "",
                label: "",
                files,
                delete: &[],
            },
        )
        .unwrap()
    };
    let (id, _) = publish(
        editor,
        ArtifactTarget::Create(channel),
        &[
            file("report.md", "Original report"),
            file("data.csv", "Name,Value\na,1"),
        ],
    );
    let reference = format!("artifact:{id}");
    publish(
        owner,
        ArtifactTarget::Revise { id, base: 1 },
        &[file("data.csv", "Name,Value\na,2")],
    );
    let post = |body: &str, file: Option<&str>, reply_to| {
        db.post_artifact_comment(
            owner,
            id,
            None,
            ArtifactFeedback {
                body,
                path: file,
                reply_to,
                lines: None,
                images: &[],
            },
        )
        .unwrap()
    };
    post("Data feedback", Some("data.csv"), None);
    let cli = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_raft"));
        command
            .env("RAFT_WORKSPACE", &path)
            .env("RAFT_AGENT", "editor")
            .args(args);
        command
    };
    let run = |args: &[&str]| cli(args).output().unwrap();
    let posted = run(&[
        "artifact",
        "comment",
        &reference,
        "--path",
        "report.md",
        "--text",
        "Report thread",
    ]);
    assert!(
        posted.status.success(),
        "{}",
        String::from_utf8_lossy(&posted.stderr)
    );
    let discussion = db.artifact_discussion(editor, id).unwrap();
    let root = discussion
        .comments
        .iter()
        .find(|comment| comment.body == "Report thread")
        .unwrap()
        .id;
    post("Unread thread reply", None, Some(root));
    let root_arg = root.to_string();
    let resolve_args = [
        "artifact",
        "resolve",
        &reference,
        &root_arg,
        "--note",
        "Confirmed",
    ];
    let held = run(&resolve_args);
    let error = String::from_utf8_lossy(&held.stderr);
    assert!(
        !held.status.success()
            && error.contains("UNSEEN_CHANGES")
            && error.contains("Unread thread reply")
    );
    assert!(!error.contains("Data feedback"));
    let discussion = db.artifact_discussion(editor, id).unwrap();
    assert!(
        discussion
            .comments
            .iter()
            .find(|c| c.id == root)
            .unwrap()
            .resolved_by
            .is_none()
    );
    assert!(
        !discussion
            .comments
            .iter()
            .any(|comment| comment.body == "Confirmed")
    );
    assert!(run(&resolve_args).status.success());
    let status = db.artifact_discussion(owner, id).unwrap();
    let seen: Vec<_> = status.comments.iter().map(|comment| comment.id).collect();
    db.mark_artifact_feedback_read(owner, id, &seen).unwrap();
    publish(
        owner,
        ArtifactTarget::Revise { id, base: 2 },
        &[file("report.md", "Updated report")],
    );

    let old = run(&["artifact", "read", &reference, "--rev", "v2"]);
    assert!(old.status.success());
    assert!(!String::from_utf8_lossy(&old.stdout).contains("Data feedback"));
    let review = || {
        let mut child = cli(&["artifact", "review", &reference])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(br#"{"idempotencyKey":"final-review","comments":[{"path":"report.md","body":"Report approved"},{"path":"data.csv","body":"Data approved"}]}"#).unwrap();
        child.wait_with_output().unwrap()
    };
    let held = review();
    let error = String::from_utf8_lossy(&held.stderr);
    assert!(
        !held.status.success()
            && error.contains("UNSEEN_CHANGES")
            && error.contains("Data feedback")
    );
    assert!(error.contains("v2  entry=") && error.contains("v3  entry="));
    let discussion = db.artifact_discussion(editor, id).unwrap();
    assert!(discussion.reviews.is_empty());
    assert!(
        !discussion
            .comments
            .iter()
            .any(|comment| comment.body == "Report approved" || comment.body == "Data approved")
    );
    let posted = review();
    assert!(
        posted.status.success(),
        "{}",
        String::from_utf8_lossy(&posted.stderr)
    );
    post("Feedback after review", None, None);
    let replayed = review();
    assert!(replayed.status.success());
    assert_eq!(replayed.stdout, posted.stdout);
    assert_eq!(db.artifact_discussion(editor, id).unwrap().reviews.len(), 1);

    let comment_args = [
        "artifact",
        "comment",
        &reference,
        "--path",
        "report.md",
        "--text",
        "Follow-up",
    ];
    let held = run(&comment_args);
    assert!(
        !held.status.success()
            && String::from_utf8_lossy(&held.stderr).contains("Feedback after review")
    );
    assert!(
        !db.artifact_discussion(editor, id)
            .unwrap()
            .comments
            .iter()
            .any(|c| c.body == "Follow-up")
    );
    assert!(run(&comment_args).status.success());
    let discussion = db.artifact_discussion(owner, id).unwrap();
    let seen: Vec<_> = discussion
        .comments
        .iter()
        .map(|comment| comment.id)
        .collect();
    db.mark_artifact_feedback_read(owner, id, &seen).unwrap();
    publish(
        owner,
        ArtifactTarget::Revise { id, base: 3 },
        &[file("report.md", "Final report")],
    );
    let read = run(&["artifact", "read", &reference]);
    assert!(read.status.success());
    assert!(String::from_utf8_lossy(&read.stdout).contains("v4  entry="));
    let posted = run(&[
        "artifact",
        "comment",
        &reference,
        "--path",
        "report.md",
        "--text",
        "Reviewed v4",
    ]);
    assert!(
        posted.status.success(),
        "{}",
        String::from_utf8_lossy(&posted.stderr)
    );
}

#[test]
fn cli_holds_publishes_until_relevant_feedback_is_shown() {
    use raft_rune::artifacts::{ArtifactFeedback, ArtifactRange, read_checkout};
    use std::fs;

    let folder = tempfile::tempdir().unwrap();
    let workspace = folder.path().join("workspace.sqlite3");
    let source = folder.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report.md"), "Initial report").unwrap();
    fs::write(source.join("data.csv"), "Name,Value\nFirst,1\n").unwrap();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_raft"))
            .env("RAFT_WORKSPACE", &workspace)
            .env_remove("RAFT_AGENT")
            .args(args)
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| {
        let output = cli(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let source_path = source.to_str().unwrap();
    let published = run(&[
        "artifact",
        "push",
        source_path,
        "--target",
        "#general",
        "--title",
        "Report",
    ]);
    let artifact = published
        .split_whitespace()
        .find(|part| part.starts_with("artifact:"))
        .unwrap();
    let id = artifact
        .strip_prefix("artifact:")
        .unwrap()
        .parse::<i64>()
        .unwrap();
    let db = Workspace::open(&workspace).unwrap();
    let owner = db.local_member().unwrap().id;
    let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
    let post = |body: &str, path: Option<&str>| {
        db.post_artifact_comment(
            reviewer,
            id,
            None,
            ArtifactFeedback {
                body,
                path,
                reply_to: None,
                lines: (path == Some("report.md")).then(|| ArtifactRange::parse("1").unwrap()),
                images: &[],
            },
        )
        .unwrap()
    };
    for index in 1..=6 {
        post(&format!("Report feedback {index}"), Some("report.md"));
    }
    fs::write(source.join("data.csv"), "Name,Value\nFirst,2\n").unwrap();
    assert!(run(&["artifact", "push", source_path]).contains("v2"));
    let old = run(&["artifact", "read", artifact, "--rev", "v1"]);
    assert!(!old.contains("Report feedback"));
    fs::write(source.join("report.md"), "Updated report").unwrap();
    let first_hold = cli(&["artifact", "push", source_path]);
    assert!(!first_hold.status.success());
    let first = String::from_utf8_lossy(&first_hold.stderr);
    assert!(first.contains("UNSEEN_CHANGES") && first.contains("Report feedback 5"));
    assert!(first.contains("  | Initial report"));
    assert!(!first.contains("Report feedback 6"));
    assert_eq!(db.artifact(owner, id).unwrap().latest, 2);
    assert_eq!(read_checkout(&source).unwrap().unwrap().version, 2);
    let second_hold = cli(&["artifact", "push", source_path]);
    assert!(!second_hold.status.success());
    let second = String::from_utf8_lossy(&second_hold.stderr);
    assert!(second.contains("Report feedback 6"));
    assert!(!second.contains("Report feedback 5"));
    assert!(run(&["artifact", "push", source_path]).contains("v3"));

    post("Whole artifact feedback", None);
    post("Data-only feedback", Some("data.csv"));
    let listed = run(&["artifact", "comments", artifact, "--path", "data.csv"]);
    assert!(listed.contains("Data-only feedback"));
    assert!(!listed.contains("Whole artifact feedback"));
    let latest = run(&["artifact", "read", artifact]);
    assert!(latest.contains("Whole artifact feedback"));
    assert!(!latest.contains("Data-only feedback"));
    assert!(!latest.contains("Report feedback"));
    fs::write(source.join("data.csv"), "Name,Value\nFirst,3\n").unwrap();
    assert!(run(&["artifact", "push", source_path]).contains("v4"));
}

#[test]
fn cli_merges_independent_artifact_edits_and_refuses_conflicting_edits() {
    use std::fs;

    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("workspace.sqlite3");
    let first = directory.path().join("first");
    let second = directory.path().join("second");
    let conflicting = directory.path().join("conflicting");
    let convergent = directory.path().join("convergent");
    fs::create_dir(&first).unwrap();
    fs::write(first.join("report.md"), b"Original report").unwrap();
    fs::write(first.join("data.csv"), b"label,value\na,1\n").unwrap();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_raft"))
            .env("RAFT_WORKSPACE", &workspace)
            .env_remove("RAFT_AGENT")
            .args(args)
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| {
        let output = cli(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let first_path = first.to_str().unwrap();
    let result = run(&[
        "artifact", "push", first_path, "--target", "#general", "--title", "Report",
    ]);
    let artifact = result
        .split_whitespace()
        .find(|word| word.starts_with("artifact:"))
        .unwrap();
    for folder in [&second, &conflicting, &convergent] {
        run(&[
            "artifact",
            "pull",
            artifact,
            "--dir",
            folder.to_str().unwrap(),
        ]);
    }
    fs::write(first.join("report.md"), b"Published report").unwrap();
    fs::write(first.join("new.txt"), b"New file").unwrap();
    assert!(run(&["artifact", "push", first_path, "--title", "Renamed report"]).contains("v2"));
    fs::write(second.join("data.csv"), b"label,value\na,2\n").unwrap();
    fs::write(second.join(".local"), b"Keep local content").unwrap();
    let merged = run(&["artifact", "push", second.to_str().unwrap()]);
    assert!(merged.contains("v3"));
    assert!(merged.contains("Merged changes"));
    assert_eq!(
        fs::read(second.join("report.md")).unwrap(),
        b"Published report"
    );
    assert_eq!(
        fs::read(second.join("data.csv")).unwrap(),
        b"label,value\na,2\n"
    );
    assert_eq!(fs::read(second.join("new.txt")).unwrap(), b"New file");
    assert_eq!(
        fs::read(second.join(".local")).unwrap(),
        b"Keep local content"
    );
    assert_eq!(
        raft_rune::artifacts::read_checkout(&second)
            .unwrap()
            .unwrap()
            .version,
        3
    );
    assert!(run(&["artifact", "read", artifact]).contains("Renamed report"));

    fs::write(conflicting.join("report.md"), b"Conflicting report").unwrap();
    let refused = cli(&[
        "artifact",
        "push",
        conflicting.to_str().unwrap(),
        "--title",
        "Another title",
    ]);
    assert!(!refused.status.success());
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(error.contains("BASE_MOVED") && error.contains("report.md") && error.contains("title"));
    assert_eq!(
        fs::read(conflicting.join("report.md")).unwrap(),
        b"Conflicting report"
    );
    assert_eq!(
        raft_rune::artifacts::read_checkout(&conflicting)
            .unwrap()
            .unwrap()
            .version,
        1
    );

    fs::write(convergent.join("report.md"), b"Published report").unwrap();
    assert!(run(&["artifact", "push", convergent.to_str().unwrap()]).contains("v3"));
    assert_eq!(
        fs::read(convergent.join("data.csv")).unwrap(),
        b"label,value\na,2\n"
    );
    assert_eq!(
        raft_rune::artifacts::read_checkout(&convergent)
            .unwrap()
            .unwrap()
            .version,
        3
    );
    fs::write(first.join(".collision"), b"Published hidden file").unwrap();
    assert!(run(&["artifact", "push", first_path, "--include-hidden"]).contains("v4"));
    fs::write(conflicting.join("report.md"), b"Original report").unwrap();
    fs::write(conflicting.join(".collision"), b"Local hidden file").unwrap();
    fs::write(conflicting.join("appendix.txt"), b"New appendix").unwrap();
    let refresh_failed = cli(&["artifact", "push", conflicting.to_str().unwrap()]);
    assert!(!refresh_failed.status.success());
    let error = String::from_utf8_lossy(&refresh_failed.stderr);
    assert!(error.contains("v5 is in SQLite") && error.contains(".collision"));
    assert_eq!(
        fs::read(conflicting.join(".collision")).unwrap(),
        b"Local hidden file"
    );
    assert_eq!(
        fs::read(conflicting.join("appendix.txt")).unwrap(),
        b"New appendix"
    );
    assert_eq!(
        raft_rune::artifacts::read_checkout(&conflicting)
            .unwrap()
            .unwrap()
            .version,
        1
    );
    assert!(run(&["artifact", "read", artifact, "--files"]).contains("appendix.txt"));
}

#[test]
fn cli_artifact_checkouts_keep_revision_bases_and_old_file_bytes() {
    use std::fs;

    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("workspace.sqlite3");
    let source = directory.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report.md"), b"Draft").unwrap();
    fs::write(source.join("data.csv"), b"3,4").unwrap();
    fs::write(source.join(".env"), b"ignored").unwrap();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_raft"))
            .env("RAFT_WORKSPACE", &workspace)
            .env_remove("RAFT_AGENT")
            .args(args)
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| {
        let output = cli(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let folder = source.to_str().unwrap();
    let published = run(&[
        "artifact",
        "push",
        folder,
        "--target",
        "#general",
        "--title",
        "Release report",
        "--announcement",
    ]);
    let id = published
        .split_whitespace()
        .find(|part| part.starts_with("artifact:"))
        .unwrap();
    assert!(published.contains("v1"));
    assert!(run(&["artifact", "list", "--query", "release report"]).contains(id));
    assert!(!run(&["artifact", "read", id]).contains(".env"));
    let copy = directory.path().join("checkout");
    run(&["artifact", "pull", id, "--dir", copy.to_str().unwrap()]);
    assert_eq!(fs::read(copy.join("data.csv")).unwrap(), b"3,4");
    fs::remove_file(copy.join("data.csv")).unwrap();
    fs::write(copy.join("report.md"), b"Final").unwrap();
    let revised = run(&[
        "artifact",
        "push",
        copy.to_str().unwrap(),
        "--delete",
        "data.csv",
        "--note",
        "Final report",
    ]);
    assert!(revised.contains("v2"));
    assert!(run(&["channel", "list"]).contains(&format!("announcement={id} v2")));
    run(&["channel", "create", "--name", "another-channel"]);
    assert!(
        !cli(&[
            "channel",
            "update",
            "--target",
            "#another-channel",
            "--name",
            "renamed",
            "--announcement",
            id,
        ])
        .status
        .success()
    );
    assert!(run(&["channel", "info", "#another-channel"]).contains("#another-channel"));
    run(&[
        "channel",
        "update",
        "--target",
        "#general",
        "--no-announcement",
    ]);
    assert!(!run(&["channel", "list"]).contains("announcement="));
    run(&[
        "channel",
        "update",
        "--target",
        "#general",
        "--announcement",
        id,
    ]);
    assert!(run(&["channel", "list"]).contains(&format!("announcement={id} v2")));
    assert!(!run(&["artifact", "read", id]).contains("data.csv"));
    assert!(run(&["artifact", "read", id, "--rev", "v1"]).contains("data.csv"));
    let pinned = format!("{id}:v1");
    let workspace_id = raft_rune::workspace::Workspace::open(&workspace)
        .unwrap()
        .artifact_workspace_id()
        .unwrap();
    let artifact_id = id.strip_prefix("artifact:").unwrap();
    let scoped = format!("raft-local:workspace/{workspace_id}/artifact/{artifact_id}/1");
    let foreign = format!("raft-local:workspace/{:032}/artifact/{artifact_id}/1", 0);
    assert!(!cli(&["artifact", "settle", &pinned]).status.success());
    assert!(run(&["artifact", "settle", id]).contains("Settled"));
    assert!(run(&["artifact", "read", id]).contains("Settled revision: v2"));
    assert!(run(&["artifact", "unsettle", id]).contains("Working"));

    run(&[
        "message",
        "send",
        "--target",
        "#general",
        "--text",
        &format!("Original {pinned}."),
    ]);
    run(&[
        "message",
        "send",
        "--target",
        "#general",
        "--text",
        &format!("Copied {scoped}."),
    ]);
    run(&[
        "message",
        "send",
        "--target",
        "#general",
        "--text",
        &format!("Foreign {foreign}."),
    ]);
    run(&[
        "message",
        "send",
        "--target",
        "#general",
        "--text",
        &format!("Latest {id}."),
    ]);
    let links = run(&["artifact", "backlinks", &pinned]);
    assert!(links.contains("message  #general  message-id="));
    assert!(links.contains("Original"));
    assert!(links.contains("Copied"));
    assert!(!links.contains("Foreign"));
    assert!(!links.contains("Latest"));

    assert!(run(&["artifact", "read", &pinned]).contains("data.csv"));
    assert!(run(&["artifact", "read", &scoped]).contains("data.csv"));
    assert!(!cli(&["artifact", "read", &foreign]).status.success());
    assert!(
        !cli(&["artifact", "read", &pinned, "--rev", "v2"])
            .status
            .success()
    );

    let export = directory.path().join("old.md");
    run(&[
        "artifact",
        "download",
        id,
        "report.md",
        "--rev",
        "1",
        "--output",
        export.to_str().unwrap(),
    ]);
    assert_eq!(fs::read(export).unwrap(), b"Draft");
    let refreshed = run(&["artifact", "push", folder]);
    assert!(refreshed.contains("v2") && refreshed.contains("Merged changes"));
    assert_eq!(fs::read(source.join("report.md")).unwrap(), b"Final");
    assert!(!source.join("data.csv").exists());
    assert_eq!(fs::read(source.join(".env")).unwrap(), b"ignored");
    assert!(run(&["artifact", "pull", id, "--dir", copy.to_str().unwrap()]).contains("v2"));
    assert!(run(&["artifact", "push", copy.to_str().unwrap()]).contains("v2"));
    let posted = run(&[
        "artifact",
        "comment",
        id,
        "--rev",
        "v1",
        "--path",
        "data.csv",
        "--text",
        "Verify the inputs.",
    ]);
    let thread = posted
        .split_whitespace()
        .find(|word| word.starts_with("comment="))
        .unwrap();
    let shown = run(&[
        "artifact", "comments", id, "--rev", "v1", "--path", "data.csv",
    ]);
    assert!(shown.contains(thread));
    assert!(shown.contains("Verify the inputs."));
    run(&[
        "artifact",
        "resolve",
        id,
        thread,
        "--note",
        "Removed in v2.",
    ]);
    assert!(run(&["artifact", "comments", id, "--path", "data.csv"]).contains("status=resolved"));
    let review_image = directory.path().join("review.png");
    image::RgbImage::from_pixel(2, 2, image::Rgb([42u8, 0, 0]))
        .save(&review_image)
        .unwrap();
    let json = serde_json::to_vec(&serde_json::json!({
        "body": "Ship check",
        "comments": [{"path": "report.md", "body": "Figures approved.", "images": [review_image],
            "anchor": {"type": "lines", "data": {"start": 1, "end": 1, "quote": "Untrusted quote"}}}],
        "idempotencyKey": "approval"
    }))
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_raft"))
        .env("RAFT_WORKSPACE", &workspace)
        .env_remove("RAFT_AGENT")
        .args(["artifact", "review", id, "--rev", "2"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&json).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let posted = String::from_utf8(output.stdout).unwrap();
    let review = posted
        .split_whitespace()
        .find(|word| word.starts_with("review="))
        .unwrap();
    let listed = run(&["artifact", "comments", id, "--review", review]);
    assert!(listed.contains("Ship check"));
    assert!(listed.contains("Figures approved."));
    assert!(listed.contains("review.png"));
    assert!(listed.contains("lines=1"));
    assert!(listed.contains("  | Final"));
    assert!(!listed.contains("Untrusted quote"));
    assert!(
        !cli(&[
            "artifact",
            "comment",
            id,
            "--path",
            "report.md",
            "--lines",
            "2",
            "--text",
            "Invalid line"
        ])
        .status
        .success()
    );
    run(&[
        "artifact",
        "comment",
        id,
        "--path",
        "report.md",
        "--lines",
        "1",
        "--text",
        "Valid line",
    ]);
    let first_image = directory.path().join("first.png");
    let second_image = directory.path().join("second.png");
    image::RgbImage::from_pixel(3, 2, image::Rgb([13u8, 0, 0]))
        .save(&first_image)
        .unwrap();
    image::RgbImage::from_pixel(2, 3, image::Rgb([29u8, 0, 0]))
        .save(&second_image)
        .unwrap();
    run(&[
        "artifact",
        "comment",
        id,
        "--text",
        "",
        "--image",
        first_image.to_str().unwrap(),
        "--image",
        second_image.to_str().unwrap(),
    ]);
    let comments = run(&["artifact", "comments", id, "--rev", "v2"]);
    assert!(comments.contains("first.png"));
    assert!(comments.contains("second.png"));
    let first = comments
        .lines()
        .find(|line| line.contains("first.png"))
        .unwrap();
    let image_id = first.split_whitespace().next().unwrap();
    let saved_image = directory.path().join("download.png");
    run(&[
        "artifact",
        "download",
        id,
        "--image",
        image_id,
        "--output",
        saved_image.to_str().unwrap(),
    ]);
    assert_eq!(
        fs::read(saved_image).unwrap(),
        fs::read(&first_image).unwrap()
    );
    let broken = directory.path().join("broken.png");
    fs::write(&broken, b"invalid image").unwrap();
    assert!(
        !cli(&[
            "artifact",
            "comment",
            id,
            "--text",
            "Will fail",
            "--image",
            first_image.to_str().unwrap(),
            "--image",
            broken.to_str().unwrap(),
        ])
        .status
        .success()
    );
    let comments = run(&["artifact", "comments", id, "--rev", "v2"]);
    assert!(!comments.contains("Will fail"));
    run(&[
        "agent", "register", "--handle", "reviewer", "--name", "Reviewer",
    ]);
    run(&["artifact", "follow", id, "--as-agent", "reviewer"]);
    run(&[
        "artifact",
        "comment",
        id,
        "--text",
        "@reviewer Please confirm these numbers.",
    ]);
    let inbox = run(&[
        "inbox",
        "check",
        "--view",
        "mentions",
        "--as-agent",
        "reviewer",
    ]);
    let notice = inbox
        .lines()
        .find(|line| line.starts_with("artifact-notice:"))
        .unwrap();
    assert!(notice.contains(id));
    let comment = notice
        .split_whitespace()
        .find(|word| word.starts_with("comment="))
        .unwrap();
    let thread = run(&[
        "artifact",
        "comments",
        id,
        "--comment",
        comment,
        "--as-agent",
        "reviewer",
    ]);
    assert!(thread.contains("Please confirm these numbers."));
    assert!(!thread.contains("Verify the inputs."));
    let notice = notice.split_whitespace().next().unwrap();
    run(&[
        "inbox",
        "dismiss",
        "--target",
        notice,
        "--as-agent",
        "reviewer",
    ]);
    let inbox = run(&[
        "inbox",
        "check",
        "--view",
        "mentions",
        "--as-agent",
        "reviewer",
    ]);
    assert!(!inbox.contains(notice));
    run(&["artifact", "unfollow", id, "--as-agent", "reviewer"]);
    run(&["artifact", "comment", id, "--text", "Archived check notes."]);
    assert!(!run(&["inbox", "check", "--as-agent", "reviewer"]).contains(id));
}

#[test]
fn cli_pull_updates_clean_checkouts_and_protects_local_files() {
    use std::fs;

    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("workspace.sqlite3");
    let source = temp.path().join("source");
    let checkout = temp.path().join("checkout");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&checkout).unwrap();
    fs::write(source.join("index.md"), "First").unwrap();
    fs::write(source.join("shape"), "Old file").unwrap();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_raft"))
            .env("RAFT_WORKSPACE", &db)
            .env_remove("RAFT_AGENT")
            .args(args)
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| {
        let output = cli(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let folder = source.to_str().unwrap();
    let copy = checkout.to_str().unwrap();
    let first = run(&[
        "artifact", "push", folder, "--target", "#general", "--title", "Report",
    ]);
    let artifact = first
        .split_whitespace()
        .find(|word| word.starts_with("artifact:"))
        .unwrap();
    run(&["artifact", "pull", artifact, "--dir", copy]);
    fs::write(checkout.join(".env"), "LOCAL=keep").unwrap();
    fs::create_dir(checkout.join("empty")).unwrap();
    fs::create_dir_all(checkout.join("notes/.local")).unwrap();
    fs::write(checkout.join("notes/.local/settings"), "keep settings").unwrap();
    let manifest_before = fs::read(checkout.join(".raft-artifact.json")).unwrap();
    fs::write(checkout.join("index.md"), "Other").unwrap();
    fs::write(source.join("index.md"), "Second").unwrap();
    fs::remove_file(source.join("shape")).unwrap();
    fs::create_dir(source.join("shape")).unwrap();
    fs::write(source.join("shape/item.txt"), "New folder").unwrap();
    run(&["artifact", "push", folder, "--delete", "shape"]);
    let lease = raft_rune::artifacts::lock_checkout(&checkout).unwrap();
    let busy = cli(&["artifact", "pull", artifact, "--dir", copy]);
    assert!(!busy.status.success());
    assert!(String::from_utf8_lossy(&busy.stderr).contains("Another Raft operation"));
    drop(lease);
    let dirty = cli(&["artifact", "pull", artifact, "--dir", copy]);
    assert!(!dirty.status.success());
    assert!(String::from_utf8_lossy(&dirty.stderr).contains("index.md"));
    assert_eq!(
        fs::read(checkout.join(".raft-artifact.json")).unwrap(),
        manifest_before
    );
    assert_eq!(
        fs::read_to_string(checkout.join("index.md")).unwrap(),
        "Other"
    );
    fs::write(checkout.join("index.md"), "First").unwrap();
    fs::write(checkout.join("notes.txt"), "not tracked").unwrap();
    assert!(
        !cli(&["artifact", "pull", artifact, "--dir", copy])
            .status
            .success()
    );
    assert_eq!(
        fs::read_to_string(checkout.join("notes.txt")).unwrap(),
        "not tracked"
    );
    fs::remove_file(checkout.join("notes.txt")).unwrap();

    assert!(run(&["artifact", "pull", artifact, "--dir", copy]).contains("v2"));
    assert_eq!(
        fs::read_to_string(checkout.join("index.md")).unwrap(),
        "Second"
    );
    assert_eq!(
        fs::read_to_string(checkout.join("shape/item.txt")).unwrap(),
        "New folder"
    );
    assert_eq!(
        fs::read_to_string(checkout.join(".env")).unwrap(),
        "LOCAL=keep"
    );
    assert_eq!(
        fs::read_to_string(checkout.join("notes/.local/settings")).unwrap(),
        "keep settings"
    );
    assert!(checkout.join("empty").is_dir());

    fs::write(source.join(".env"), "ARTIFACT=published").unwrap();
    run(&["artifact", "push", folder, "--include-hidden"]);
    let conflict = cli(&["artifact", "pull", artifact, "--dir", copy]);
    assert!(!conflict.status.success());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("conflicts with a local item"));
    assert_eq!(
        fs::read_to_string(checkout.join(".env")).unwrap(),
        "LOCAL=keep"
    );
    assert_eq!(
        fs::read_to_string(checkout.join("index.md")).unwrap(),
        "Second"
    );
    assert!(run(&["artifact", "pull", artifact, "--dir", copy, "--rev", "1"]).contains("v1"));
    assert_eq!(
        fs::read_to_string(checkout.join("shape")).unwrap(),
        "Old file"
    );
    assert_eq!(
        fs::read_to_string(checkout.join(".env")).unwrap(),
        "LOCAL=keep"
    );
}

#[test]
fn cli_supports_multi_human_accounts_oar_and_parity_commands() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("parity.sqlite3");
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_raft"))
            .args(args)
            .env("RAFT_WORKSPACE", &workspace)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "raft {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    // Auth & multi-human accounts
    let who = run(&["auth", "whoami"]);
    assert!(who.contains("Kind: human"));
    assert!(who.contains("Role: owner"));

    let created = run(&[
        "user",
        "create",
        "--handle",
        "alice",
        "--name",
        "Alice Chen",
        "--role",
        "admin",
        "--description",
        "Design lead",
    ]);
    assert!(created.contains("@alice"));
    let users = run(&["user", "list"]);
    assert!(users.contains("@alice"));
    assert!(users.contains("Alice Chen"));
    let info = run(&["user", "info", "@alice"]);
    assert!(info.contains("Design lead"));
    let srv = run(&["server", "info", "--humans"]);
    assert!(srv.contains("humans=2"));
    assert!(srv.contains("@alice"));

    // OAR runtimes inventory & agent runtime preset configuration
    let runtimes = run(&["agent", "runtimes", "--json"]);
    assert!(runtimes.contains("\"claude\""));
    assert!(runtimes.contains("\"codex\""));
    assert!(runtimes.contains("\"opencode\""));
    run(&[
        "agent",
        "register",
        "--handle",
        "bot",
        "--name",
        "Build Bot",
    ]);
    let cfg = run(&[
        "agent",
        "configure",
        "--handle",
        "bot",
        "--runtime",
        "codex",
        "--program",
        "codex",
        "--model",
        "gpt-5.4",
        "--wake-on",
        "direct,mention",
    ]);
    assert!(cfg.contains("OAR runtime 'codex'"));

    // Message edit, save/unsave, forward, task convert, delete, check
    run(&["channel", "create", "--name", "shipping"]);
    let msg_id = run(&[
        "message",
        "send",
        "--target",
        "#general",
        "--text",
        "Draft release notes for @alice",
    ])
    .trim()
    .to_owned();
    run(&[
        "message",
        "edit",
        "--message-id",
        &msg_id,
        "--text",
        "Updated release notes for @alice",
    ]);
    assert!(run(&["message", "resolve", &msg_id]).contains("Updated release notes"));
    run(&["message", "save", "--message-id", &msg_id]);
    run(&["message", "unsave", "--message-id", &msg_id]);
    let fwd = run(&[
        "message",
        "forward",
        "--message-id",
        &msg_id,
        "--target",
        "#shipping",
        "--note",
        "FYI",
    ]);
    assert!(fwd.contains("Forwarded message"));
    let conv = run(&[
        "task",
        "convert",
        "--target",
        "#general",
        "--message-id",
        &msg_id,
        "--title",
        "Finalize release notes",
    ]);
    assert!(conv.contains("#general:#1"));

    // Context search/read, Knowledge, Focus, Mentions, and Message check as Alice
    let ctx_search = run(&["context", "search", "--query", "release"]);
    assert!(ctx_search.contains("Messages ("));
    assert!(ctx_search.contains("Finalize release notes"));
    let ctx_task = run(&["context", "read", "--target", "#general:#1"]);
    assert!(ctx_task.contains("Finalize release notes"));

    assert!(run(&["knowledge", "list"]).contains("oar"));
    assert!(run(&["knowledge", "get", "oar"]).contains("OAR Agent Runtimes"));
    assert!(run(&["knowledge", "search", "--query", "artifact"]).contains("artifacts"));

    run(&["focus", "set", "#general:#1", "--note", "Shipping prep"]);
    let focus = run(&["focus", "show"]);
    assert!(focus.contains("#general:#1"));
    assert!(focus.contains("Shipping prep"));
    run(&["focus", "clear"]);
    assert!(run(&["focus", "show"]).contains("No active focus"));

    // Switch to Alice: see mention and drain unread via message check
    run(&["user", "switch", "@alice"]);
    assert!(run(&["auth", "whoami"]).contains("Handle: @alice"));
    assert!(run(&["mention", "list"]).contains("Updated release notes"));
    assert!(run(&["message", "check"]).contains("Updated release notes"));

    // Switch back to owner, delete temp message and temp channel
    run(&["user", "switch", "@you"]);
    let temp_id = run(&[
        "message",
        "send",
        "--target",
        "#shipping",
        "--text",
        "Temporary",
    ])
    .trim()
    .to_owned();
    run(&["message", "delete", "--message-id", &temp_id]);
    run(&["channel", "delete", "#shipping"]);
}

#[test]
fn cli_serves_http_tokens_and_syncs_remote_raft_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let primary = dir.path().join("primary.sqlite3");
    let replica = dir.path().join("replica.sqlite3");
    let run_on = |ws: &std::path::Path, args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_raft"))
            .args(args)
            .env("RAFT_WORKSPACE", ws)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "raft {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    run_on(&primary, &["channel", "create", "--name", "interop"]);
    run_on(
        &primary,
        &[
            "message",
            "send",
            "--target",
            "#interop",
            "--text",
            "Hello from primary server",
        ],
    );
    let token_out = run_on(
        &primary,
        &["server", "token", "create", "--name", "replica"],
    );
    let raw_token = token_out.lines().last().unwrap().trim().to_owned();
    assert!(raw_token.starts_with("raft_tok_"));
    assert!(run_on(&primary, &["server", "token", "list"]).contains("replica"));

    let mut server =
        raft_rune::server_interop::RaftHttpServer::start(primary.clone(), "127.0.0.1:0", None)
            .unwrap();
    let url = server.base_url();

    run_on(
        &replica,
        &["server", "connect", "--url", &url, "--token", &raw_token],
    );
    let synced = run_on(&replica, &["server", "sync"]);
    assert!(synced.contains("1 channels created"));
    assert!(synced.contains("messages imported"));
    let read = run_on(&replica, &["message", "read", "--target", "#interop"]);
    assert!(read.contains("Hello from primary server"));
    run_on(&replica, &["server", "disconnect"]);

    run_on(&primary, &["server", "token", "revoke", "1"]);
    assert!(run_on(&primary, &["server", "token", "list"]).contains("revoked"));
    server.stop();
}

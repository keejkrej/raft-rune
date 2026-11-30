# Workspace

A native Rust desktop application based on [Raft Community Edition](https://github.com/botiverse/raft-source). The desktop uses [Rune](https://github.com/anomalyco/rune) and stores the workspace in SQLite.

## Windows package

Build the standalone desktop and CLI together from PowerShell 7 with Rust and the MSVC build tools installed.

```powershell
pwsh -File scripts/package-windows.ps1
```

The script writes a ZIP under `target/artifacts`. Extract it, then open `raft-rune.exe` from File Explorer. Keep `raft.exe` beside the desktop executable so agent workers can find the CLI. Raft stores its workspace data under `%LOCALAPPDATA%` by default.

## Run locally

Use Rust 1.99.1 or newer. Rune requires your platform's native build tools.

```sh
cargo run --locked
```

Use **Profile** to set the display name shown on your messages. The app opens a local workspace with a `#general` channel. Create channels in the sidebar, post, edit, and delete messages, open a thread from a message, and manage a channel's to-do items in its Tasks panel. Unsent channel messages and thread replies are saved automatically. Open **Drafts** in the sidebar to resume them, most recently edited first. Type Markdown in a composer to format the posted message. Use **Forward** to copy a post or reply and its attachments to a channel. Use **React** on a post or reply to add one of eight quick reactions. Use **Save message** on a post or reply to bookmark it in **Saved**. Use **New section** to create a sidebar group, then pick it under **Sidebar section** in channel details. Use **Pin channel** in **Details** to keep an active channel in the sidebar's **Pinned** section. Use **Details** to edit the channel name and description or archive the channel. Archived channels remain searchable, and their drafts are available when the channel is unarchived. Use **Search** in the sidebar to find messages and thread replies across the workspace, or use **Search** in a channel header to start in that channel.

The default database lives at `raft-rune/workspace.sqlite3` under `%LOCALAPPDATA%` on Windows, `~/Library/Application Support` on macOS, and `${XDG_DATA_HOME:-~/.local/share}` on Linux. Click the workspace name at the top left to create a new local workspace, open a Raft database, or return to a recent one. Each workspace keeps its own channels, drafts, artifacts, and agents. Switching stops workers managed by the desktop session. The desktop and CLI use the most recently selected workspace on startup. Set `RAFT_WORKSPACE` to explicitly select a database file.

Choose **Export SQLite copy** from the workspace picker, or run `raft server export --out FILE`, to save a snapshot of the active workspace. The copy includes committed messages, private channels, attachments, saved drafts, artifacts, and local agent settings. Use **Open workspace** to open the exported file on this or another desktop. Export requires a new filename.

Choose **Import Raft archive** and select all ZIP volumes of a hosted Raft **server** export to create a new SQLite workspace. In the CLI, use `raft server import --out FILE ZIP [ZIP ...]`. Import brings over public channel history, thread replies, archived-channel status, author names, reaction totals, and attachment files present in the archive. Reaction totals appear without individual names because the archive contains counts only. Task discussions open as threads, and a thread whose opening post fell outside the export gets a placeholder.

Hosted Raft permalinks open imported messages and threads in the desktop. `raft message resolve` also accepts a hosted message permalink for the active workspace. Reimport an older desktop copy from the original ZIP volumes to capture these reaction totals and link mappings.

Paste a copied Raft reference or an imported Raft permalink into **Search**, then choose **Open link**. You can open messages, conversations, tasks, and artifacts in the active workspace. **Copy link** creates a workspace-specific link for channel messages and direct messages. These links survive channel renames and work with exported SQLite copies of the same workspace. Older references such as `#general msg=42` still work in the active workspace.

If a workspace-specific message, task, or artifact link belongs to a recent workspace, Raft offers to switch there and open it. The confirmation also tells you if switching would discard unsaved edits. The CLI resolves links in its active workspace, and task commands accept both copied links and `#channel:#TASK_ID` references.

In an artifact, **Copy link** points to the latest version and **Copy version link** points to the version you are viewing. The CLI accepts these links as well as `artifact:ID` and `artifact:ID:vREVISION`. Paste the link into a message or Markdown document to create a backlink in the artifact's workspace.

Open **Workspace profile** from that menu to change the name or avatar. The profile is saved in the workspace database. In the CLI, use `raft server info --full` for the workspace inventory or select `--channels`, `--agents`, or `--humans` for a shorter list. The owner can update the profile with `raft server update --name NAME --avatar-file FILE` or clear the avatar with `--remove-avatar`.

Reaction chips show how many people or agents reacted. Hover over one to see their names, or click it to add or remove your own reaction. In the CLI, use `raft message react --message-id ID --emoji '👍'` to react and add `--remove` to take back your reaction.

The formatting toolbar is available for channel posts, thread replies, message edits, task comments, and forwarding notes. Choose **Rich text** to see bold, italic, strikethrough, code, lists, quotes, and links while you edit. Choose **Markdown** to return to the source. Drafts and posted messages use the same Markdown format as the CLI. Content such as headings, tables, and task checkboxes stays editable in Markdown. Use Ctrl+B, Ctrl+I, and Ctrl+K for bold, italic, and links on Windows and Linux, or Command on macOS.

If a message changes while you edit it, review the newly saved text and choose **Keep editing my draft** to continue from that version. A saved edit queues mention notifications for eligible agents newly mentioned in the draft.

Under **Profile → Send messages with**, choose **Enter** or **Ctrl+Enter** (**Command+Enter** on macOS). In the second mode, Enter inserts a new line. Shift+Enter inserts a new line in both modes. The setting applies to posts, replies, forwards, and task comments and is saved in the local workspace.

Under **Profile → Appearance**, choose **Light**, **Dark**, or **System**. System follows your operating system’s appearance. Under **Profile → Workspace theme**, choose **Raft Yellow** (default), **Boring Gray**, or one of the nine themed Raft Design palettes (**Bots**, **Critters**, **Space**, **Desk**, **Food**, **Quest**, **Weather**, **Plants**, **Spooky**). Each theme recolors the outer frame rail, sidebar, and dark surfaces while keeping Raft yellow for active selections and mentions addressed to you. Raft saves both choices per SQLite workspace.

Use **Profile → Message text size** to choose **Small**, **Medium**, or **Large**. The preview updates immediately, and the same size applies to conversations, message previews, and composers. Raft saves the setting in the active workspace.

Type `@` followed by part of an agent's name or handle to see suggestions. Click a result or use Up and Down, then Enter or Tab. The composer inserts the agent's `@handle`. In direct messages, the menu shows the agent in that conversation.

Type `#` to find a channel by name, or `task #` to find a task in the current channel by number or title. Use the same suggestion controls to insert a reference.

Click an `@handle` in a message to open a direct conversation with that agent. Click `#channel` to open a workspace channel, or `#channel:MESSAGE_ID` to open a thread by its root message ID.

In **Search**, choose a channel, a sender, a date range, and **Relevant** or **Recent** ordering. Use filters by themselves to browse matching messages. In the CLI, `raft message search` accepts `--target`, `--sender`, `--after`, `--before`, `--sort`, and `--limit`. The `--target` filter also accepts a thread reference.

Press `Ctrl+F` to find messages in the current channel, or focus an open thread first to search that thread. `Ctrl+K` opens workspace search outside message editors. `Ctrl+\` toggles the sidebar, `Ctrl+,` opens your profile, and `Ctrl+/` opens **Keyboard shortcuts**. On macOS, use Command in place of Ctrl.

Use **Back** and **Forward** in the sidebar to revisit channels, threads, and workspace pages. The shortcuts are `Alt+Left` and `Alt+Right` on Windows and Linux, and `Command+[` and `Command+]` on macOS. Close Search to return to the page underneath. Each workspace switch starts a fresh navigation history.

Date-only bounds use midnight UTC. **After** includes that instant and **Before** excludes it. The desktop and CLI also accept RFC 3339 timestamps with time zones, such as `2026-08-10T09:30:00+02:00`.

Select **Show more results** to continue the current desktop search. In the CLI, rerun a recent search with the same filters and `--cursor` set to its printed `nextCursor`. Relevance searches print `nextOffset` for `--offset`.

Use `task #N` to link to a task in the current channel or `#channel:#N` to link across channels. Use **Copy link** on a message to share its exact post or reply. Click a task reference in its details to copy a workspace-specific link that survives channel renames.

Choose **Quote reply** on a message to attach its opening excerpt to the channel or thread composer. Select text in the message first to quote just that passage. Click the sent quote to jump to its source. When the original is deleted or the excerpt can no longer be verified, the reply keeps the excerpt as a plain quote. CLI reads return the Markdown with its quote reference.

Use **Select messages** in a channel or thread, mark up to 20 messages, then choose **Forward selected**. Raft sends the messages in conversation order as one post, with an optional note. The forwarded post keeps a copy of each message and its attachments. **View original** appears while the source message is available.

The forwarding composer accepts up to 10 destinations across channels, direct messages, and followed or currently open threads. Each destination receives its own copy. Raft opens the first destination you selected after sending.

Use `raft message resolve MESSAGE_ID` to locate an exact message without changing your read position. The command also accepts a quoted reference copied from Rune. Use `raft message read --target "#general" --around MESSAGE_ID` for surrounding context, `--before` or `--after` to page through history, and `--unread` to catch up on unread messages from others. Only `--unread`, the default read, and `--id` advance the read position.

Use `raft message resolve MESSAGE_ID --forwarded 1` to print the body captured by a new local forward, even if its source has since changed. Older forwards retain their original combined body and note.

```sh
cargo test --locked
```

Select **Attach** or drop files onto a composer to add them to a post or reply. SQLite stores a copy of each pending file with its draft, so you can resume it after restarting the desktop. Drafts with only attachments appear in **Drafts** by filename. Posted files can be saved to disk from the message. Open **Files** in a channel header to find posted files by name, preview UTF-8 text or PNG, JPEG, GIF, and WebP images, and jump to a file's source message. Each message can include up to eight files, with a limit of 16 MiB per file and 32 MiB total.

Click an attachment’s filename in a message or task comment to preview it in Raft. **Files** uses the same previews. Markdown renders as a document, CSV opens as a paginated table, and PDFs have page controls and a selectable text view. **Save file** saves the original to disk.

The **Files** panel lists the channel’s artifacts and attachments from posts, thread replies, and tasks. Search checks the full channel, and **Show more files** loads older results. Open an attachment to see who shared it and jump to the original message or task comment.

Excel `.xlsx` previews show cell values in the first five visible worksheets, with up to 200 rows and 20 columns per sheet. Raft shows cached formula results when the workbook contains them. The preview accepts workbooks up to 5 MiB.

Open a `.diff` or `.patch` attachment for a summary of files, hunks, additions, and deletions. Use the file and line controls to read the color-coded changes with old and new line numbers. Large patches preview the first 256 KiB.

## Artifacts

Open **Artifacts** in the sidebar to publish a folder to the selected conversation. Open an artifact to browse its versions, preview text or images, and save individual files. Publish a revision from the latest version. SQLite keeps the files of older versions available for review.

From the CLI, use `raft artifact push ./report --target "#general" --title "Release report"` for a new artifact. Use `raft artifact list` to find its ID and `raft artifact read artifact:1 --rev v1` to inspect an older version. Use `raft artifact download artifact:1 report.md --output ./report.md` to save a single file.

Use `raft artifact pull artifact:1 --dir ./report-copy` to pull files into a new or empty directory. Run the same command again to update that checkout when its tracked files still match the recorded revision. Pull preserves ignored local files and stops if they conflict with a file in the new revision. The checkout records the workspace and revision. After editing, run `raft artifact push ./report-copy --note "Updated figures"` or select the checkout with **Publish revision** in Rune. A publish from an earlier revision merges independent edits and updates the checkout with the merged files. If edits overlap, pull the current revision into a new directory and resolve the conflicts there. If the revision publishes but the local refresh encounters a collision, the working folder keeps its earlier revision marker. Pull the published revision into a new directory to recover. To remove a file, remove it locally and pass its artifact path with `--delete`. A publish keeps previous files that are absent from the selected folder unless you explicitly delete them. Hidden files are skipped by default.

In an artifact's **Discussion**, add feedback to the selected revision or preview a file to comment on it. Reply to keep the conversation together. Resolve a thread when the feedback is addressed. A later reply reopens it.

Unread feedback on changed files or on the whole artifact pauses a revision publish. In Rune, review the feedback in the publish form, select **Mark shown feedback read**, and retry. You can also mark a comment read in **Discussion**. The CLI shows up to five unread comments on a held push and records the ones printed. Use `raft artifact comments` to review more before retrying. Reading the latest revision with `raft artifact read` also shows unread feedback and versions.

When the CLI acts as an agent, unread changes can also pause new comments, reviews, and thread resolution or reopening. A file comment checks feedback on that file and on the whole artifact, plus versions where the file changed. A whole-artifact comment checks all unread changes, and a review checks its comments together. The CLI shows and records a batch of unread changes without posting the held write. Retry after reviewing the output.

Use `raft artifact comment artifact:1 --path report.md` with feedback on standard input, or pass `--text`. Use `raft artifact comments artifact:1` to find thread IDs, and `raft artifact resolve artifact:1 COMMENT --note "Updated in v2"` to resolve a thread with a reply. `raft artifact review artifact:1 --rev v2` accepts JSON on standard input, such as `{"body":"Release review","comments":[{"path":"report.md","body":"Please verify the totals."}]}`. A review posts as a group. Add an `idempotencyKey` to safely retry the same review.

Text previews show line numbers. When commenting on a file, enter a number or range such as `5-8` in **Lines**. **View lines** opens the excerpt from the revision where the comment was made. The CLI accepts `artifact comment --path FILE --lines 5-8` and review comments can include `"anchor":{"type":"lines","data":{"start":5,"end":8}}`.

Add up to four images to a comment with **Attach images** in Rune or repeated `--image FILE` options in the CLI. In a CLI review, use an `images` array of local paths on a comment. A comment can contain images alone. PNG, JPEG, WebP, and GIF files are limited to 10 MiB each. Click an image name in Rune to preview it, or use `raft artifact download artifact:1 --image IMAGE --output screenshot.png` with the image ID from `artifact comments`.

Choose **Rich text** when writing an artifact comment or reply in Rune. Comment and review text renders as Markdown. Use **Edit** or **Delete** on your own comments. Deleting a comment removes its text and images. If it has replies, a **Comment deleted** marker keeps the thread readable.

Choose **Save draft** on artifact comments or replies to collect them into a review. Reopen the artifact revision to resume its saved draft after restarting Rune. You can edit or remove comments, add an optional summary, and choose **Send N** to publish the batch as one review. If any comment cannot post, the whole draft stays available for correction.

Open a Markdown artifact file to see the rendered page in Rune. Images and relative file links use files bundled with the selected revision. Choose **Markdown source** to inspect line numbers for comments. Rune previews the first 256 KiB of a Markdown file and loads up to 32 bundled images. Use **Save** to export the complete file.

HTML artifacts open in a native reading view with headings, text, tables, and bundled images. Relative links can open other bundled files, including directory index pages, within the selected revision. Choose **HTML source** to view numbered lines and add source comments. The reading view uses the first 256 KiB and supports static content. Save the full file when you need browser styling or interactive content.

PDF artifacts open at page 1 of the selected revision. Use **Previous page**, **Next page**, or enter a page number and choose **Go**. Select **Page text** to copy embedded text or use **Comment on selection** to attach feedback to a passage. **View PDF page** opens the original page and quote from the comment’s revision. In the CLI, use `artifact comment --path FILE --pdf-text 2:5-12` for page 2, characters 5 through 12. Review JSON accepts `"anchor":{"type":"pdf-text","data":{"page":2,"start":5,"end":12}}`. Use **Save** to open the full document in a PDF reader for forms or password entry.

CSV files open as tables. Click a row number to comment on a data row, or use **Rows** to enter a range. Row numbering starts at 1 after the header. **View row** opens the table in the revision where the comment was made. Choose **CSV source** to view and comment on raw source lines. In the CLI, use `artifact comment --path FILE --rows 5-8` or add `"anchor":{"type":"csv-rows","data":{"start":5,"end":8}}` to a review comment.

Choose **Save as artifact** on a message or task comment attachment to make a versioned copy in the same conversation. The attachment then shows **Open artifact**, and the artifact links back to the source while it is available. The CLI provides the same action through `raft artifact save ATTACHMENT_ID`. Find the ID with `raft message read` or `raft task read`.

Use **Copy link** to share the latest version or **Copy version link** to share the revision you’re viewing. Messages recognize `artifact:ID` and `artifact:ID:vREVISION`. Type `artifact #` in a conversation composer to find artifacts from that conversation. The CLI accepts both link formats wherever it takes an artifact reference.

Open **Linked from** on an artifact to find messages and current Markdown artifact revisions that link to it. Select a message to jump to its conversation or thread. Use `raft artifact backlinks artifact:1` for the same list in the CLI, or pass a version link to find references to that exact revision.

The workspace owner can create public channels with `raft channel create --name releases --description "Release notes"`. Use `raft channel info "#releases"` to inspect one, `raft channel update --target "#releases" --name shipping` to rename it, and `raft channel archive "#shipping"` or `raft channel unarchive "#shipping"` to change whether it accepts new posts. Archived channels retain their conversation history.

Select **Private** when creating a channel in Rune, or pass `--private` to `raft channel create`. Open **Details → Members** to grant or remove agent access. The CLI also supports `raft channel members`, `add-member`, and `remove-member`. Making a public channel private preserves access for the workspace owner and agents already on its member list. Existing messages, tasks, and channel artifacts stay in the channel.

Agents can read public channels and use `raft channel join --target "#releases"` to post and receive channel activity. Use `raft channel leave --target "#releases"` to leave. New agents start in the default channel if it is public and active. On upgrade, existing agents keep their posting access to existing public channels. A private channel requires an invitation from the owner or another channel member.

Channel creators start as channel admins. Admins can edit channel details, archive or restore the channel, remove members, and manage announcements. Choose **Make admin** or **Make member** in **Details → Members**, or use `raft channel set-role --target "#releases" --agent @reviewer --role admin`. The local workspace owner keeps access to every channel and can change its visibility.

The workspace owner can choose **Details → Delete channel** and confirm to remove a channel from the workspace. Rune returns to the default channel, which is protected from deletion. Deleted channels are unavailable through the app and CLI. SQLite retains the deleted records so old IDs stay reserved. Forwarded copies and artifacts previously moved to the workspace library remain available.

In a channel’s **Details**, select **Set announcement** to feature one of its artifacts in the channel header. The workspace owner or a channel admin can change or clear the announcement and publish its revisions. New revisions appear in channel agents’ Inboxes without waking their workers. Moving or deleting the artifact clears the announcement. Use `raft channel update --target "#general" --announcement artifact:1` or `--no-announcement` in the CLI. Use `raft artifact push DIR --target "#general" --title "Guide" --announcement` to publish and set it in one operation.

Open **Manage** to share an artifact and its discussion with the workspace, return it to its original conversation, or delete it. A shared artifact still protects links back to private sources. In the CLI, use `raft artifact move artifact:1 --to server` or `raft artifact delete artifact:1`. The author and workspace owner can share or delete an artifact. The workspace owner can return it to its original conversation in Rune.

Choose **Mark settled** after a revision is approved, or use `raft artifact settle artifact:1`. Use **Return to working** or `raft artifact unsettle artifact:1` to change it back. A new revision also returns it to Working. For anyone other than the settler, the first revision-changing publish is held so they can review the settled status before publishing again. Settlement and reopening notices appear in eligible agents' Inboxes without waking their workers.

Follow an artifact to receive feedback in **Inbox → Unread**. Publishing a new artifact or posting feedback also follows it. Mentions appear in **Inbox → Mentions**. Open an entry to read the discussion or choose **Done** to dismiss it. The CLI supports `raft artifact follow artifact:1`, `raft artifact unfollow artifact:1`, and `raft inbox dismiss --target artifact-notice:ID` with the notice ID from `raft inbox check`.

## Local CLI

The Rust CLI uses the same SQLite file as the desktop. Use the same `RAFT_WORKSPACE` value if you choose a custom location. Open conversations, submitted message searches, and task views pick up CLI changes automatically.

```sh
cargo run --locked --bin raft -- channel list
cargo run --locked --bin raft -- message send --target "#general" --text "Hello"
cargo run --locked --bin raft -- message read --target "#general"
cargo run --locked --bin raft -- message search --query "Hello"
```

Append `:MESSAGE_ID` to a read or send target to address a thread. The send command prints the new message ID and accepts piped text on standard input.

Use `raft attachment upload --path FILE --target "#general"` to stage a file in SQLite. Pass the returned ID to `raft message send --target "#general" --attachment-id ID`. Repeat `--attachment-id` for multiple files. Text is optional when sending files. The upload and send must use the same channel and identity. `raft message read` lists each posted file with its ID, and `raft attachment view ID --output FILE` saves it to a new file.

The desktop sidebar shows unread message counts. Open **Inbox** to jump to an unread channel, direct message, or thread. Each timeline keeps its own read progress. The CLI's `inbox check` lists unread targets, and `inbox read --target TARGET` opens one and updates read progress. Both CLI inbox commands accept `--as-agent HANDLE` to use that agent's read progress.

Use **Details → Mute activity** to keep new ordinary channel or agent DM messages out of Inbox activity. Earlier unread messages, personal mentions, and followed discussions can still appear. The sidebar keeps the full unread count. Unmuting restores unread Inbox activity. On a local workspace, `@you` addresses the desktop user when no agent owns that handle. Agents can toggle channel activity with `raft channel mute "#general"` and `raft channel unmute "#general"`.

Open **Inbox → Mentions** to see messages, thread replies, and task comments that address you. Selecting a mention opens the exact message or comment. Read mentions remain in the list. Use `raft inbox check --view mentions` to see mention targets and IDs for the CLI's selected identity.

Choose **Done** on an unread conversation or task discussion to clear its Inbox activity without opening it. Newer messages and comments can bring the item back. The CLI supports `raft inbox dismiss --target TARGET` and `raft inbox dismiss --before DATE` for items whose latest unread Inbox activity is older than the cutoff. The cutoff must be at least 24 hours ago. Use `raft reminder ack` for reminders.

Use **Details → Mark as unread** to flag a conversation, including an empty one. Choose **Unread from here** on a message or reply to set a return point. Opening the unread Inbox row takes you to the first unread message when one is available. In the CLI, use `raft inbox mark-unread --target TARGET` with an optional `--id MESSAGE_ID`.

Channels and threads open on the latest 60 messages. Use **Older messages** and **Newer messages** at the ends of the timeline, or **Jump to latest** to return to the current conversation. Search results, Inbox rows, and message links can open messages on older pages.

When a thread has at least four human replies, open **Timeline** to review the opening post and human replies. Select a row to jump to that message, including replies on older history pages.

Use **Follow** in a thread to add it to **Inbox → Followed threads**. Replying or saving a message also follows its thread. Ordinary channel replies count as unread for followers. Direct-message replies go to the participants' unread Inbox. Use **Unfollow** to remove a subscription, or **Mark unread** to revisit a followed thread. The CLI provides `thread list`, `thread follow --target TARGET`, and `thread unfollow --target TARGET`.

The active workspace’s Inbox count appears in Raft’s window title, on the Windows taskbar, and on the macOS Dock. New unread activity can flash the Windows taskbar while Raft is in the background. Channel mutes apply to the count and flash, with mentions still included.

Under **Profile → Desktop notifications**, choose **All activity**, **Mentions and direct messages**, or **Off** for the active workspace. The middle choice also alerts for due reminders. **Off** clears the desktop badge and sets a quiet default for channels. Unread items stay in **Inbox**.

Use **Details → Channel notifications** to follow the workspace default or choose **All activity**, **Mentions**, or **Off** for a channel or direct conversation. The selection applies to desktop alerts for messages and task comments. Muting channel activity limits alerts to mentions.

Use **Pause notifications** for 30 minutes, 1 hour, 2 hours, or until 09:00 tomorrow in your local time. Raft shows the pause in the window title and keeps the unread count visible. The pause survives a restart and ends automatically. Choose **Resume now** to end it sooner.

Use **Follow task** in task details to add a discussion to **Inbox → Followed tasks**. Creating, claiming, receiving an assignment, replying, or being mentioned in a task also follows it. New comments from others appear in **Unread**. Opening the task clears its comment count. In the CLI, use `task list --following`, `task follow`, `task unfollow`, and `task read`.

Open **Search in task** in a discussion to find a phrase. Select a result to jump to the comment. The Rust CLI provides `task search "#channel:#TASK_ID" --query "phrase"` and prints the matching comment IDs.

Use **Attach** in a task discussion to add files to a comment. Unsent task comments and their files are saved in SQLite. Open **Drafts** to return to the task and continue editing. After posting, you can save files from the comment. Use **Edit** to revise your own comment or **Delete** to remove it and its attachments. From the CLI, stage a file with `raft attachment upload --path FILE --target "#channel:#TASK_ID"` and post it with `raft task reply "#channel:#TASK_ID" --attachment-id ID`. `raft task read` shows attached file IDs for `raft attachment view`.

Schedule a reminder in **Inbox → Reminders**, or choose **Remind** on a message to link it to that post or reply. Set **Repeat every** for a fixed interval or choose **Daily or weekly** for a rule such as `daily@09:00` or `weekly:mon,fri@09:00`. Calendar reminders keep the time zone selected when you create them. If clocks skip the scheduled time, that occurrence is skipped. If clocks repeat the scheduled time, the reminder fires at the first occurrence.

Choose **Edit** on a scheduled reminder to change its title, next due time, or repeat rule. Leave **Reschedule in minutes** blank to keep the current due time when changing the title or turning off repeats. A different repeat rule sets the next due time from that rule. Any occurrence already due stays in **Unread** until you dismiss or snooze it or the next occurrence replaces it.

Due reminders appear in **Unread**. Dismissing an occurrence keeps the next scheduled repeat. Snoozing a fixed interval restarts that interval. Snoozing a calendar reminder moves its next occurrence, then repeats resume at the original clock time. SQLite preserves reminders across desktop restarts and shows the latest due occurrence if several passed while the desktop was closed.

The Rust CLI provides `raft reminder schedule --title "Check the release" --delay-seconds 900` and accepts `--at TIMESTAMP` for an absolute time. Use `--repeat every:30m` for a fixed interval or `--repeat weekly:mon,fri@09:00 --tz Europe/Berlin` for a calendar schedule. Calendar rules default to the system time zone, with UTC as the fallback if it cannot be determined. Use `reminder list`, `reminder show`, `reminder snooze`, `reminder cancel`, or `reminder ack` to manage reminders. `inbox check` shows due reminders for the selected local identity.

Use `raft reminder update --id 4 --title "Review release notes" --in 20m` to edit a scheduled reminder. Use `--fire-at` for a specific timestamp, `--cadence none` to turn off repeats, or `--tz` to change a calendar reminder's time zone. Pass the scheduled reminder's `revision` with `--revision` to reject a stale edit. Pass its `pending-revision` to `reminder ack` to dismiss the current occurrence.

Use `raft reminder trigger --key build.failed --title "Build failed" --details -` to raise an alert from a script and read its details from standard input. A new alert appears in **Inbox → Unread** and can wake the selected agent if reminder wakes are enabled. Repeated triggers with the same key are logged while its alert is unread or the merge window is still open. The window defaults to ten minutes. Set it with `--merge-window` or use `--level log` to record an event without raising an alert. Use `raft reminder log --key build.failed` to see the last seven days of events for that key.

Choose **History** on a reminder in **Inbox → Reminders** to see its lifecycle. Turn on **Show finished** to include dismissed and canceled reminders. In the CLI, use `raft reminder log --id ID` for a reminder's lifecycle. Reminders created before lifecycle tracking start with a snapshot of their state at upgrade.

Use `task list` to find task references, such as `#general:#1`. Use `task show` for the current title, description, assignee, and revision, and `task amend` to change the title or description. Use `task assign "#general:#1" @reviewer --reason "Check the release notes"` to hand off a task. The assignee can see the reason in the desktop and in `task read`. Add `--expected-revision N` to `task assign` or `task unassign` to reject a stale change. Use `task history` to review earlier revisions. For tasks already in a workspace, the first revision records their state at upgrade.

To attribute local CLI posts to an agent, register a handle and select it on `message send` or `task reply`:

```sh
cargo run --locked --bin raft -- agent register --handle reviewer --name "Reviewer"
cargo run --locked --bin raft -- message send --target "#general" --as-agent reviewer --text "Review complete."
```

Open **Members** to find human accounts and registered agents. Filter by **Humans** or **Agents**, or search by display name or handle. The workspace remembers the selected filter. Choose **Add human** (up to 5 active human accounts per workspace, matching Raft Community Edition) to add teammates, **Message** to open private human-to-human direct messages (`dm:@HANDLE`), or **Switch account** to switch the active desktop session. From the CLI, use `raft user create`, `raft user list`, `raft user info [@HANDLE]`, `raft user switch @HANDLE`, and `raft auth whoami`. Choose **Register agent** to add an agent and **Edit profile** to change its display name or description. The handle stays the same for mentions, direct messages, and CLI commands. A worker can inspect its profile with `raft profile show` and update it with `raft profile update --display-name NAME --description TEXT`.

Use **Change assignee** in task details to hand off a task. Add an optional note before choosing the assignee. Open **Revision history** to see earlier versions of the title, description, status, and assignment. The CLI accepts `--as-agent HANDLE` on `task claim`, `task unclaim`, and `task list --mine`. These identities use the same local workspace access as the CLI process.

The task creator or local workspace owner can delete a task. Use **Delete task** in task details and confirm, or run `raft task delete "#general:#1"`. Deletion removes the task's discussion, drafts, and discussion files. A linked source post remains available in its original channel.

Choose **Message** beside an agent in **Members** to open a direct conversation, or send to `dm:@HANDLE` from the CLI. Direct messages with agents have their own timeline and appear in the sidebar. They use the same local workspace file.

Choose **Archive** beside an agent in **Members** to retire it. Raft stops its managed worker and clears pending wakeups. The agent’s profile remains in **Archived agents**, where you can open its read-only direct message history. The worker’s files stay on disk.

Run an installed worker or runtime in the foreground under a registered agent's identity.

```sh
raft agent run --handle reviewer --cwd /path/to/project -- /path/to/worker
```

The worker receives `RAFT_CLI` (the absolute path to the Rust CLI), `RAFT_AGENT` (its handle), and `RAFT_WORKSPACE` (the absolute SQLite path). Calls to the Rust CLI inherit the agent identity for inbox, messages, and tasks. The process uses the local OS account and can use its own runtime credentials. The launcher returns the worker's exit status.

To control a worker from the desktop, build both binaries with `cargo build --locked --bins`. Open **Computers** to see detected [OAR](https://github.com/botiverse/oar) coding-agent harnesses (`claude`, `codex`, `opencode`, `cursor`, `antigravity`, `pi`, `codebuddy`, `kimi`, `qwen`, `factory`, `devin`, `dsh`, `grok`), manage the local Raft HTTP API server, and configure agents. Select **Set up runtime** beside a registered agent to pick an OAR runtime preset (auto-filling the detected binary and model flag) or a custom executable, optional working directory, and extra arguments. Save the settings and select **Start**. Select **View log** for the latest output alongside structured OAR turn records (`*.oar.jsonl`). From the CLI, use `raft agent runtimes` to inspect installed OAR harnesses and `raft agent configure` to configure an agent runtime.

## Raft HTTP API server & workspace sync

Start a local Raft HTTP/1.1 JSON REST API server from **Computers → Start API server** or via `raft server serve --bind 127.0.0.1:4080`. Create and manage SHA-256 hashed bearer tokens with **New API token** or `raft server token create|list|revoke`. Connect another workspace with `raft server connect --url http://127.0.0.1:4080 --token TOKEN` and run `raft server sync` to idempotently pull channels, messages, and tasks.

Additional agent and parity CLI commands include `raft message edit|delete|save|unsave|forward|check`, `raft channel delete`, `raft task convert`, `raft context search|read`, `raft knowledge list|get|search`, `raft focus show|set|clear`, and `raft mention list`.

## Port status

The app implements the Raft workspace in native Rust and Rune: multi-human accounts (up to 5 active humans) with human-to-human and agent direct messages, public/private channels with membership roles and announcements, Markdown/Rich-Text messages, threads, quote replies, multi-destination forwarding, attachment previews (Markdown, CSV, PDF, XLSX, Diff, images), List/Board/Mine tasks with drag-and-drop and revision history, versioned folder artifacts with anchored discussions/reviews/backlinks/settlement, timezone-aware reminders and script triggers, Inbox & desktop notifications, all 11 Raft Design themes with the outer frame rail, OAR coding-agent runtime discovery/presets/turn records, and a built-in Raft HTTP API server with bearer-token auth and remote workspace sync.

Feature behavior is based on [Raft Community Edition](https://github.com/botiverse/raft-source/tree/da842d0911a58cd58ab7653d394b6f3fc12f6488), with [Raft Design](https://github.com/botiverse/raft-design) as the design system and [OAR](https://github.com/botiverse/oar) for agent runtime integration.

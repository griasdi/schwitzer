//! What the window showed when the app restarted for an update, so the new process opens
//! there: page, room, the open task or draft, unsaved text, the focused input and the
//! window's place.

use std::io;
use std::path::{Path, PathBuf};

use iced::advanced::widget::Id;
use iced::widget::operation;
use iced::widget::selector;
use iced::widget::text_editor::{self, Cursor, Position};
use iced::{Task, window};
use schwitzer_proto::{RoomId, now_ms};
use serde::{Deserialize, Serialize};

use super::list::reveal;
use super::logic::Group;
use super::open_task::Restored;
use super::{App, Expanded, Forms, Message, Page, TaskDraft};
use crate::update;

/// The file in the data directory; written just before the restart, removed when read.
const FILE: &str = "resume.json";
/// An older file is from an earlier run, not from the restart that just happened.
const MAX_AGE_MS: u64 = 120_000;
/// How long the new process waits for the restored element to show before giving up.
const FOCUS_WAIT_MS: u64 = 30_000;

/// The element to focus or reveal once the restored page shows it.
pub(super) struct PendingFocus {
    focus: Option<&'static str>,
    until_ms: u64,
}

/// Where the window was on screen, in logical pixels: outer position (`None` where the
/// platform does not tell, as on Wayland), inner size and whether it was maximized.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Placement {
    pub position: Option<(f32, f32)>,
    pub size: (f32, f32),
    pub maximized: bool,
}

/// The ids of the inputs whose focus survives a restart.
pub const FOCUSABLE: [&str; 16] = [
    "proposal-title",
    "proposal-body",
    "task-title",
    "task-body",
    "plan-editor",
    "note-input",
    "name-input",
    "mcp-port-input",
    "projects-dir-input",
    "new-project-name",
    "project-name-input",
    "repo-input",
    "server-url",
    "room-name",
    "room-key",
    "quick-idea",
];
/// The text editors among [`FOCUSABLE`]; they keep their cursor, text inputs resume at the end.
pub const EDITORS: [&str; 4] = ["proposal-body", "task-body", "plan-editor", "quick-idea"];

/// What the window showed when the app restarted for an update: the new process opens there.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
pub struct Resume {
    /// The version that wrote the file; the new process says "Updated to …" when it differs.
    pub from_version: String,
    pub written_ms: u64,
    pub page: Page,
    pub selected: Option<RoomId>,
    pub expanded: Option<Expanded>,
    pub collapsed: Vec<Group>,
    pub sessions_open: bool,
    /// `false` in a file from a version without it.
    #[serde(default)]
    pub members_open: bool,
    /// `false` in a file from a version without it.
    #[serde(default)]
    pub proposal_folded: bool,
    /// `false` in a file from a version without it.
    #[serde(default)]
    pub plan_folded: bool,
    pub forms: Forms,
    pub task_draft: Option<(String, Text)>,
    pub plan_draft: Option<Text>,
    /// The open task's note field; empty in a file from a version that kept it in `forms`.
    #[serde(default)]
    pub note: String,
    /// Widget id of the focused input, one of [`FOCUSABLE`].
    pub focus: Option<String>,
    /// The window's place; `None` in a file from a version without it.
    #[serde(default)]
    pub placement: Option<Placement>,
    /// On an unconfirmed first-start page: its projects folders and entered WSL distros.
    /// `None` otherwise. A file from an older version has the page that lay under the
    /// first-start page, and this field alone says it was showing.
    #[serde(default)]
    pub first_start: Option<(Vec<PathBuf>, Vec<String>)>,
}

/// A text editor's content and cursor (`text_editor::Cursor`, byte columns).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Text {
    pub text: String,
    pub line: usize,
    pub column: usize,
    /// The other end of the selection: line and column.
    pub selection: Option<(usize, usize)>,
}

impl Text {
    pub fn of(content: &text_editor::Content) -> Self {
        let cursor = content.cursor();
        Self {
            text: content.text(),
            line: cursor.position.line,
            column: cursor.position.column,
            selection: cursor.selection.map(|p| (p.line, p.column)),
        }
    }

    /// The editor content with the cursor and selection put back, clamped into the text.
    pub fn content(&self) -> text_editor::Content {
        let mut content = text_editor::Content::with_text(&self.text);
        let position = clamp(&content, self.line, self.column);
        let selection = self.selection.map(|(l, c)| clamp(&content, l, c));
        content.move_to(Cursor {
            position,
            selection,
        });
        content
    }
}

/// `line` and byte `column` inside `content`: past the end goes to the last line, and a column
/// past the line's end or inside a character goes to the line's end.
fn clamp(content: &text_editor::Content, line: usize, column: usize) -> Position {
    let line = line.min(content.line_count().saturating_sub(1));
    let text = content.line(line).map(|l| l.text).unwrap_or_default();
    let column = if text.is_char_boundary(column) {
        column
    } else {
        text.len()
    };
    Position { line, column }
}

/// A text editor's content in a serde field as [`Text`]: `#[serde(with = "resume::editor")]`.
pub mod editor {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{Text, text_editor};

    pub fn serialize<S: Serializer>(
        content: &text_editor::Content,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        Text::of(content).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<text_editor::Content, D::Error> {
        Ok(Text::deserialize(deserializer)?.content())
    }
}

/// Writes `resume` into `dir` through a temporary file and a rename.
pub fn write(dir: &Path, resume: &Resume) -> io::Result<()> {
    let json = serde_json::to_vec(resume).map_err(io::Error::other)?;
    crate::settings::write_atomic(&dir.join(FILE), &json)
}

/// Removes the resume file from `dir`; an error other than a missing file is logged.
pub fn remove(dir: &Path) {
    let path = dir.join(FILE);
    if let Err(e) = std::fs::remove_file(&path)
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!("cannot remove {}: {e}", path.display());
    }
}

/// Reads and removes the resume file in `dir`; `None` without one, for an unreadable one and
/// for one written more than two minutes before `now_ms`.
pub fn take(dir: &Path, now_ms: u64) -> Option<Resume> {
    let path = dir.join(FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!("cannot read {}: {e}", path.display());
            remove(dir);
            return None;
        }
    };
    remove(dir);
    match serde_json::from_slice::<Resume>(&bytes) {
        Ok(resume) if now_ms.abs_diff(resume.written_ms) <= MAX_AGE_MS => Some(resume),
        Ok(_) => None,
        Err(e) => {
            tracing::warn!("unreadable {}: {e}", path.display());
            None
        }
    }
}

/// Where the window is now: `None` without a window and for a minimized one, whose
/// position is no place on screen (Windows reports -32000).
pub(super) fn placement() -> Task<Option<Placement>> {
    window::latest().then(|id| {
        let Some(id) = id else {
            return Task::done(None);
        };
        window::is_minimized(id).then(move |minimized| {
            if minimized == Some(true) {
                return Task::done(None);
            }
            window::position(id).then(move |position| {
                window::size(id).then(move |size| {
                    window::is_maximized(id).map(move |maximized| {
                        Some(Placement {
                            position: position.map(|p| (p.x, p.y)),
                            size: (size.width, size.height),
                            maximized,
                        })
                    })
                })
            })
        })
    })
}

/// Asks which widget has the focus and where the window is, then restarts (`Message::Restart`).
pub(super) fn restart_task() -> Task<Message> {
    iced::advanced::widget::operate(iced::advanced::widget::operation::focusable::find_focused())
        .collect()
        .then(|ids| {
            let focus = ids.into_iter().next();
            placement().map(move |placement| Message::Restart(focus.clone(), placement))
        })
}

/// The resume file of a restart for an update, taken in `main` before the window opens: it
/// places the window, then `App::boot` opens the page.
pub struct Resumed(pub(super) Option<Resume>);

impl Resumed {
    /// Takes the resume file from the data directory (see [`take`]).
    pub fn take() -> Self {
        Self(take(&crate::settings::data_dir(), now_ms()))
    }

    /// `settings` with the window's size, position and maximized state from before the
    /// restart; unchanged without a file or without a placement in it.
    pub fn place(&self, settings: window::Settings) -> window::Settings {
        let Some(p) = self.0.as_ref().and_then(|r| r.placement) else {
            return settings;
        };
        window::Settings {
            size: iced::Size::new(p.size.0, p.size.1),
            position: p.position.map_or(window::Position::Default, |(x, y)| {
                window::Position::Specific(iced::Point::new(x, y))
            }),
            maximized: p.maximized,
            ..settings
        }
    }
}

impl App {
    /// Writes what the window shows for the new process, starts it and exits (for an installed
    /// update or after the graphics device was lost). The exit skips every destructor, so
    /// nothing of the old process removes what the new one already set up (the remote control
    /// socket).
    pub(super) fn restart(
        &mut self,
        focus: Option<&iced::advanced::widget::Id>,
        placement: Option<Placement>,
    ) {
        let Some(program) = &self.program else {
            tracing::error!("cannot restart: this program's file is unknown");
            return;
        };
        let snapshot = self.snapshot(focus, placement);
        if let Err(e) = write(&self.data_dir, &snapshot) {
            self.banner = Some(format!("Cannot restart: {e}"));
            return;
        }
        if let Err(e) = update::restart(&program.path) {
            remove(&self.data_dir);
            self.banner = Some(format!("Cannot restart: {e}"));
            return;
        }
        self.client.shutdown();
        std::process::exit(0);
    }

    /// After a restart for an update: looks whether the element to focus or reveal shows yet;
    /// gives up after a while (a task page needs the room from the server first).
    pub(super) fn pending_focus(&mut self) -> Task<Message> {
        let Some(pending) = &self.resume_focus else {
            return Task::none();
        };
        if self.now_ms > pending.until_ms {
            self.resume_focus = None;
            return Task::none();
        }
        let target = pending.focus.or(match self.open_task.expanded() {
            Some(Expanded::Task(_)) => Some("open-task"),
            Some(Expanded::New { .. }) => Some("new-task"),
            None => None,
        });
        let Some(target) = target else {
            self.resume_focus = None;
            return Task::none();
        };
        selector::find(selector::id(target)).map(|found| Message::ResumeFocus(found.is_some()))
    }

    /// Focuses and reveals what the window showed before the restart, now that it shows.
    pub(super) fn apply_pending_focus(&mut self) -> Task<Message> {
        let Some(pending) = self.resume_focus.take() else {
            return Task::none();
        };
        let mut tasks = Vec::new();
        if let Some(id) = pending.focus {
            tasks.push(operation::focus(id));
            // iced cannot read a text input's cursor: those resume at the end.
            if !EDITORS.contains(&id) {
                tasks.push(operation::move_cursor_to_end(id));
            }
        }
        match self.open_task.expanded() {
            Some(Expanded::Task(_)) => tasks.push(reveal("open-task")),
            Some(Expanded::New { .. }) => tasks.push(reveal("new-task")),
            None => {}
        }
        Task::batch(tasks)
    }

    /// What the window shows now; `focus` is the focused widget.
    pub(super) fn snapshot(&self, focus: Option<&Id>, placement: Option<Placement>) -> Resume {
        Resume {
            from_version: schwitzer_release::VERSION.to_owned(),
            written_ms: now_ms(),
            page: self.page,
            selected: self.selected,
            expanded: self.open_task.expanded(),
            collapsed: self.collapsed.iter().copied().collect(),
            sessions_open: self.sessions_open,
            members_open: self.members_open,
            proposal_folded: self.open_task.proposal_folded,
            plan_folded: self.open_task.plan_folded,
            forms: self.forms.clone(),
            task_draft: self
                .open_task
                .task_draft
                .as_ref()
                .map(|draft| (draft.title.clone(), Text::of(&draft.body))),
            plan_draft: self.open_task.plan_draft.as_ref().map(Text::of),
            note: self.open_task.note.clone(),
            focus: focus
                .and_then(|id| FOCUSABLE.into_iter().find(|f| *id == Id::new(f)))
                .map(str::to_owned),
            placement,
            first_start: (self.page == Page::FirstStart).then(|| {
                (
                    self.settings.projects_dirs.clone().unwrap_or_default(),
                    self.settings.wsl_distros.clone(),
                )
            }),
        }
    }

    /// Opens what `r` describes. The room and the open task or draft come back only when the
    /// room is still joined.
    pub(super) fn apply_resume(&mut self, r: Resume) {
        // The first-start page stays until the member confirms it; the file's page is not
        // applied over it, and a file's `FirstStart` is no page of a process that is past it.
        if self.page != Page::FirstStart {
            self.page = match r.page {
                Page::FirstStart => Page::Main,
                page => page,
            };
        }
        self.sessions_open = r.sessions_open;
        self.members_open = r.members_open;
        self.collapsed = r.collapsed.into_iter().collect();
        let joined = r.selected.filter(|room| self.rooms.contains(*room));
        if let Some(room) = joined {
            // Not `select`, which drops the drafts.
            self.selected = Some(room);
            self.open_task.restore(
                room,
                Restored {
                    expanded: r.expanded,
                    proposal_folded: r.proposal_folded,
                    plan_folded: r.plan_folded,
                    task_draft: r.task_draft.map(|(title, body)| TaskDraft {
                        title,
                        body: body.content(),
                    }),
                    plan_draft: r.plan_draft.as_ref().map(Text::content),
                    note: r.note,
                },
            );
            self.sync_project_form();
        }
        if self.page == Page::FirstStart
            && let Some((dirs, distros)) = r.first_start
        {
            self.settings.projects_dirs = Some(dirs);
            self.settings.wsl_distros = distros;
            self.read_project_dirs();
        }
        let mut forms = r.forms;
        if forms.mcp_port.is_empty() {
            forms.mcp_port = std::mem::take(&mut self.forms.mcp_port);
        }
        self.forms = forms;
        if r.from_version != schwitzer_release::VERSION {
            self.notify(&format!("Updated to {}", schwitzer_release::VERSION));
        }
        let focus = r
            .focus
            .and_then(|f| FOCUSABLE.into_iter().find(|id| *id == f));
        if focus.is_some() || self.open_task.expanded().is_some() {
            self.resume_focus = Some(PendingFocus {
                focus,
                until_ms: now_ms() + FOCUS_WAIT_MS,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Forms` has no `PartialEq` (an editor content has none): compare what is written.
    impl PartialEq for Forms {
        fn eq(&self, other: &Self) -> bool {
            serde_json::to_value(self).unwrap() == serde_json::to_value(other).unwrap()
        }
    }

    fn text(text: &str, line: usize, column: usize, selection: Option<(usize, usize)>) -> Text {
        Text {
            text: text.to_owned(),
            line,
            column,
            selection,
        }
    }

    fn resume(written_ms: u64) -> Resume {
        let room = RoomId([7; 32]);
        Resume {
            from_version: "0.1.0".to_owned(),
            written_ms,
            page: Page::Main,
            selected: Some(room),
            expanded: Some(Expanded::New { idea: true }),
            collapsed: vec![Group::Closed],
            sessions_open: false,
            members_open: true,
            proposal_folded: true,
            plan_folded: true,
            forms: Forms {
                server_url: "weida://x".to_owned(),
                room_name: String::new(),
                room_key: String::new(),
                name: "alice".to_owned(),
                mcp_port: "13401".to_owned(),
                repo: String::new(),
                new_project: String::new(),
                project_name: "smoke".to_owned(),
                new_projects_dir: String::new(),
                proposal_title: "Restart test".to_owned(),
                proposal_body: text("hello\nworld", 1, 2, None).content(),
                quick_idea: text_editor::Content::new(),
            },
            task_draft: Some(("Title".to_owned(), text("body", 0, 4, Some((0, 1))))),
            plan_draft: None,
            note: "half a note".into(),
            focus: Some("proposal-body".to_owned()),
            placement: Some(Placement {
                position: Some((-8.0, 120.5)),
                size: (520.0, 700.0),
                maximized: true,
            }),
            first_start: Some((vec![PathBuf::from("/code")], vec!["Ubuntu".to_owned()])),
        }
    }

    #[test]
    fn written_resume_is_taken_once() {
        let dir = tempfile::tempdir().unwrap();
        let now = now_ms();
        write(dir.path(), &resume(now)).unwrap();
        assert!(!dir.path().join("resume.json.tmp").exists());
        assert_eq!(take(dir.path(), now + 1_000), Some(resume(now)));
        assert!(!dir.path().join(FILE).exists());
        assert_eq!(take(dir.path(), now + 1_000), None);
    }

    #[test]
    fn stale_resume_is_dropped_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let now = now_ms();
        write(dir.path(), &resume(now - MAX_AGE_MS - 1)).unwrap();
        assert_eq!(take(dir.path(), now), None);
        assert!(!dir.path().join(FILE).exists());
    }

    #[test]
    fn resume_from_an_older_version_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let now = now_ms();
        let mut old = serde_json::to_value(resume(now)).unwrap();
        let fields = old.as_object_mut().unwrap();
        fields.remove("placement");
        fields.remove("members_open");
        fields.remove("proposal_folded");
        fields.remove("plan_folded");
        fields.remove("first_start");
        fields.remove("note");
        fields["forms"]
            .as_object_mut()
            .unwrap()
            .insert("note".to_owned(), serde_json::json!("an old note"));
        fields.insert("chosen_projects".to_owned(), serde_json::json!([]));
        fields["forms"].as_object_mut().unwrap().remove("mcp_port");
        std::fs::write(dir.path().join(FILE), old.to_string()).unwrap();
        assert_eq!(
            take(dir.path(), now + 1_000),
            Some(Resume {
                placement: None,
                first_start: None,
                members_open: false,
                proposal_folded: false,
                plan_folded: false,
                note: String::new(),
                forms: Forms {
                    mcp_port: String::new(),
                    ..resume(now).forms
                },
                ..resume(now)
            })
        );
    }

    #[test]
    fn garbage_is_dropped_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE), "{not json").unwrap();
        assert_eq!(take(dir.path(), now_ms()), None);
        assert!(!dir.path().join(FILE).exists());
    }

    #[test]
    fn out_of_range_cursor_is_clamped() {
        // Line 9 is past the end; column 3 is inside "é"; column 99 is past line 0's end.
        let back = Text::of(&text("ab\ncdé", 9, 3, Some((0, 99))).content());
        assert_eq!(back.text, "ab\ncdé");
        assert_eq!((back.line, back.column), (1, "cdé".len()));
        assert_eq!(back.selection, Some((0, 2)));
    }

    #[test]
    fn text_keeps_its_cursor_and_selection() {
        for t in [
            text("hello world", 0, 6, None),
            text("first\nsecond line\nthird", 1, 3, Some((2, 5))),
            text("", 0, 0, None),
        ] {
            assert_eq!(Text::of(&t.content()), t);
        }
    }
}

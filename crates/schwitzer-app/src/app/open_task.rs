//! The task or draft open in place in the list and everything that hangs on it. Opening another
//! element drops the rest; a reply that belongs to another task leaves it alone.

use iced::widget::text_editor;
use schwitzer_proto::{Part, RoomId, Task as RoomTask};

use super::annotations::AnnotationDraft;
use super::logic;
use super::revisions::TaskPage;
use super::{Expanded, OpenMarkdown, TaskDraft};

/// The task or draft open in place in the list, and everything that hangs on it: its drafts,
/// folds, note, sub-page, comment draft and parsed Markdown. Changing what is open drops the
/// rest; replies for another task leave it alone.
#[derive(Default)]
pub(super) struct OpenTask {
    /// What is open, in which room; changed only through `open`, `close`, `back` and `restore`.
    opened: Option<(RoomId, Expanded)>,
    /// The unsaved title and details of the open task.
    pub task_draft: Option<TaskDraft>,
    /// The unsaved plan of the open task.
    pub plan_draft: Option<text_editor::Content>,
    /// Whether the Proposal block is folded; every task opens unfolded.
    pub proposal_folded: bool,
    /// Whether the Plan block is folded; every task opens unfolded.
    pub plan_folded: bool,
    /// The note field.
    pub note: String,
    /// The sub-page that fills the main page: the text for reading, its history or a
    /// suggestion under review; on the main page only, not kept over a restart.
    pub page: Option<TaskPage>,
    /// The comment being written on a block.
    pub annotating: Option<AnnotationDraft>,
    /// Whether resolved comments show.
    pub show_resolved: bool,
    /// Details, plan and notes parsed as Markdown.
    pub md: OpenMarkdown,
}

/// What one Back undid.
pub(super) enum Back {
    Comment,
    Page,
    Task,
    Nothing,
}

/// What keeping the sub-page in step with the room asks of the app.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Settled {
    Nothing,
    Notice(&'static str),
    ReloadHistory { task: u64, part: Part },
}

/// What resume.json restores.
pub(super) struct Restored {
    pub expanded: Option<Expanded>,
    pub proposal_folded: bool,
    pub plan_folded: bool,
    pub task_draft: Option<TaskDraft>,
    pub plan_draft: Option<text_editor::Content>,
    pub note: String,
}

impl OpenTask {
    pub fn expanded(&self) -> Option<Expanded> {
        self.opened.map(|(_, what)| what)
    }

    /// The open task's room and number; `None` for a draft or nothing.
    pub fn task(&self) -> Option<(RoomId, u64)> {
        match self.opened {
            Some((room, Expanded::Task(number))) => Some((room, number)),
            _ => None,
        }
    }

    /// Whether task `number` of `room` is open.
    pub fn is(&self, room: RoomId, number: u64) -> bool {
        self.task() == Some((room, number))
    }

    /// Opens `what` in `room`; a different element first drops everything else.
    pub fn open(&mut self, room: RoomId, what: Expanded) {
        if self.opened != Some((room, what)) {
            self.clear();
        }
        self.opened = Some((room, what));
    }

    /// Closes what is open and drops everything that hangs on it.
    pub fn close(&mut self) {
        self.opened = None;
        self.clear();
    }

    /// Undoes one level: the comment draft, else the sub-page, else the open element.
    pub fn back(&mut self) -> Back {
        if self.annotating.take().is_some() {
            return Back::Comment;
        }
        if self.page.take().is_some() {
            return Back::Page;
        }
        if self.opened.is_some() {
            self.close();
            return Back::Task;
        }
        Back::Nothing
    }

    /// Opens the reading page of `part` of the open task; false when no task is open.
    pub fn read(&mut self, part: Part) -> bool {
        let Some((_, task)) = self.task() else {
            return false;
        };
        self.page = Some(TaskPage::Reading { task, part });
        true
    }

    /// The details of task `number` were saved.
    pub fn task_saved(&mut self, room: RoomId, number: u64) {
        if self.is(room, number) {
            self.task_draft = None;
        }
    }

    /// The plan of task `number` was saved.
    pub fn plan_saved(&mut self, room: RoomId, number: u64) {
        if self.is(room, number) {
            self.plan_draft = None;
        }
    }

    /// A note on task `number` was added.
    pub fn note_added(&mut self, room: RoomId, number: u64) {
        if self.is(room, number) {
            self.note.clear();
        }
    }

    /// A comment on task `number` was saved.
    pub fn annotation_saved(&mut self, room: RoomId, number: u64) {
        if self.is(room, number) && self.annotating.as_ref().is_some_and(|d| d.task == number) {
            self.annotating = None;
        }
    }

    /// A comment on task `number` was refused: its draft can be sent again.
    pub fn annotation_failed(&mut self, room: RoomId, number: u64) {
        if !self.is(room, number) {
            return;
        }
        if let Some(draft) = self.annotating.as_mut().filter(|d| d.task == number) {
            draft.sending = false;
        }
    }

    /// Suggestion `id` of task `number` was applied or discarded: its review page closes.
    pub fn suggestion_settled(&mut self, room: RoomId, number: u64, id: u64) {
        if self.is(room, number)
            && matches!(&self.page, Some(TaskPage::Suggestion { id: shown, .. }) if *shown == id)
        {
            self.page = None;
        }
    }

    /// Applying or discarding suggestion `id` of task `number` failed: its buttons work again.
    pub fn suggestion_failed(&mut self, room: RoomId, number: u64, id: u64) {
        if !self.is(room, number) {
            return;
        }
        if let Some(TaskPage::Suggestion {
            id: shown, busy, ..
        }) = &mut self.page
            && *shown == id
        {
            *busy = false;
        }
    }

    /// Keeps the sub-page in step with the room; `open` is the open task as the room has it and
    /// `on_main` whether the main page shows. Closes the page when the main page, the open task,
    /// the text read or the suggestion went away (Ctrl+N, Ctrl+, , a room or project switch, a
    /// task that vanished or lost its plan), asks to reload a history that a new version made
    /// stale and recomputes a suggestion's diff after its part changed.
    pub fn settle(&mut self, open: Option<&RoomTask>, on_main: bool) -> Settled {
        let Some(mut page) = self.page.take() else {
            return Settled::Nothing;
        };
        let page_task = match &page {
            TaskPage::Reading { task, .. }
            | TaskPage::History { task, .. }
            | TaskPage::Suggestion { task, .. } => *task,
        };
        let Some(open) = open.filter(|t| {
            on_main && t.number == page_task && self.task().is_some_and(|(_, n)| n == t.number)
        }) else {
            return Settled::Nothing;
        };
        let mut settled = Settled::Nothing;
        match &mut page {
            TaskPage::Reading { part, .. } => {
                if !logic::has_text(open, *part) {
                    return Settled::Nothing;
                }
            }
            TaskPage::History {
                task,
                part,
                versions,
                ..
            } => {
                let newest = versions
                    .as_ref()
                    .map(|l| l.first().map_or(0, |v| v.version));
                if newest.is_some_and(|v| v != open.version(*part)) {
                    *versions = None;
                    settled = Settled::ReloadHistory {
                        task: *task,
                        part: *part,
                    };
                }
            }
            TaskPage::Suggestion {
                id, loaded, busy, ..
            } => {
                if !*busy && !open.suggestions.iter().any(|s| s.id == *id) {
                    return Settled::Notice("The suggestion was applied or discarded");
                }
                if let Some(l) = loaded
                    && l.against != open.version(l.suggestion.part)
                {
                    l.rediff(open);
                }
            }
        }
        self.page = Some(page);
        settled
    }

    /// Re-parses the open task's details, plan and notes where their text changed.
    pub fn refresh_markdown(&mut self, open: Option<&RoomTask>) {
        self.md.sync(open);
    }

    /// Opens `restored.expanded` in `room` with the restored drafts, folds and note.
    pub fn restore(&mut self, room: RoomId, restored: Restored) {
        self.opened = restored.expanded.map(|what| (room, what));
        self.proposal_folded = restored.proposal_folded;
        self.plan_folded = restored.plan_folded;
        self.task_draft = restored.task_draft;
        self.plan_draft = restored.plan_draft;
        self.note = restored.note;
    }

    /// Drops the drafts, the note, the sub-page and the comment draft, and unfolds Proposal and
    /// Plan: the next task opens with both shown.
    fn clear(&mut self) {
        self.task_draft = None;
        self.plan_draft = None;
        self.proposal_folded = false;
        self.plan_folded = false;
        self.note.clear();
        self.page = None;
        self.annotating = None;
        self.show_resolved = false;
    }
}

#[cfg(test)]
mod tests {
    use schwitzer_proto::{MemberId, Priority, Revision, Stage, Suggestion};

    use super::*;

    const ROOM: RoomId = RoomId([1; 32]);
    const OTHER_ROOM: RoomId = RoomId([2; 32]);

    fn room_task(number: u64, suggestions: &[u64]) -> RoomTask {
        RoomTask {
            number,
            project: 1,
            title: format!("task {number}"),
            body: "body".into(),
            plan: "plan".into(),
            stage: Stage::Planned,
            priority: Priority::Normal,
            author: MemberId([1; 32]),
            created_ms: 0,
            updated_ms: 0,
            claim: None,
            notes: Vec::new(),
            waits_for: Vec::new(),
            details_version: 1,
            plan_version: 2,
            suggestions: suggestions
                .iter()
                .map(|&id| Suggestion {
                    id,
                    part: Part::Plan,
                    version: 2,
                    author: MemberId([2; 32]),
                    agent: None,
                    note: String::new(),
                    at_ms: 0,
                })
                .collect(),
            annotations: Vec::new(),
            votes: Vec::new(),
        }
    }

    fn draft() -> TaskDraft {
        TaskDraft {
            title: "title".into(),
            body: text_editor::Content::new(),
        }
    }

    fn comment(task: u64) -> AnnotationDraft {
        AnnotationDraft {
            task,
            part: Part::Details,
            quote: "body".into(),
            version: 1,
            text: text_editor::Content::with_text("a comment"),
            sending: true,
        }
    }

    #[test]
    fn a_reply_for_another_task_keeps_the_open_drafts() {
        let mut open = OpenTask::default();
        open.open(ROOM, Expanded::Task(1));
        open.task_draft = Some(draft());
        open.open(ROOM, Expanded::Task(2));
        assert!(open.task_draft.is_none());

        open.task_draft = Some(draft());
        open.plan_draft = Some(text_editor::Content::with_text("plan"));
        open.note = "half a note".into();
        open.task_saved(ROOM, 1);
        open.plan_saved(ROOM, 1);
        open.note_added(ROOM, 1);
        open.task_saved(OTHER_ROOM, 2);
        open.plan_saved(OTHER_ROOM, 2);
        open.note_added(OTHER_ROOM, 2);
        assert!(open.task_draft.is_some());
        assert!(open.plan_draft.is_some());
        assert_eq!(open.note, "half a note");

        open.task_saved(ROOM, 2);
        assert!(open.task_draft.is_none());
        open.plan_saved(ROOM, 2);
        assert!(open.plan_draft.is_none());
        open.note_added(ROOM, 2);
        assert!(open.note.is_empty());
    }

    #[test]
    fn a_comment_reply_for_another_task_keeps_the_comment() {
        let mut open = OpenTask::default();
        open.open(ROOM, Expanded::Task(2));
        open.annotating = Some(comment(2));
        open.annotation_saved(ROOM, 1);
        open.annotation_failed(ROOM, 1);
        assert!(open.annotating.as_ref().is_some_and(|d| d.sending));
        open.annotation_failed(ROOM, 2);
        assert!(open.annotating.as_ref().is_some_and(|d| !d.sending));
        open.annotation_saved(ROOM, 2);
        assert!(open.annotating.is_none());
    }

    #[test]
    fn opening_the_open_task_again_keeps_its_drafts_and_closing_drops_everything() {
        let mut open = OpenTask::default();
        open.open(ROOM, Expanded::Task(1));
        open.task_draft = Some(draft());
        open.plan_folded = true;
        open.note = "note".into();
        open.open(ROOM, Expanded::Task(1));
        assert!(open.task_draft.is_some());
        assert!(open.plan_folded);
        // The same number in another room is another task.
        open.open(OTHER_ROOM, Expanded::Task(1));
        assert!(open.task_draft.is_none());
        open.task_draft = Some(draft());
        open.annotating = Some(comment(1));
        open.show_resolved = true;
        open.close();
        assert_eq!(open.expanded(), None);
        assert!(open.task_draft.is_none());
        assert!(open.annotating.is_none());
        assert!(!open.show_resolved);
        assert!(open.note.is_empty());
    }

    #[test]
    fn back_drops_the_comment_then_the_page_then_the_task() {
        let mut open = OpenTask::default();
        open.open(ROOM, Expanded::Task(1));
        assert!(open.read(Part::Details));
        open.annotating = Some(comment(1));
        assert!(matches!(open.back(), Back::Comment));
        assert!(open.page.is_some());
        assert!(matches!(open.back(), Back::Page));
        assert_eq!(open.task(), Some((ROOM, 1)));
        assert!(matches!(open.back(), Back::Task));
        assert_eq!(open.expanded(), None);
        assert!(matches!(open.back(), Back::Nothing));
        assert!(!open.read(Part::Details));
    }

    #[test]
    fn settling_drops_a_vanished_suggestion_and_reloads_a_newer_history() {
        let mut open = OpenTask::default();
        open.open(ROOM, Expanded::Task(1));
        open.page = Some(TaskPage::Suggestion {
            task: 1,
            id: 7,
            loaded: None,
            busy: false,
        });
        assert_eq!(
            open.settle(Some(&room_task(1, &[7])), true),
            Settled::Nothing
        );
        assert!(open.page.is_some());
        assert_eq!(
            open.settle(Some(&room_task(1, &[])), true),
            Settled::Notice("The suggestion was applied or discarded")
        );
        assert!(open.page.is_none());

        let revision = |version| Revision {
            version,
            author: None,
            agent: None,
            at_ms: 0,
            title: String::new(),
            text: "plan".into(),
        };
        open.page = Some(TaskPage::History {
            task: 1,
            part: Part::Plan,
            versions: Some(vec![revision(1)]),
            selected: 1,
            diff: Vec::new(),
        });
        assert_eq!(
            open.settle(Some(&room_task(1, &[])), true),
            Settled::ReloadHistory {
                task: 1,
                part: Part::Plan
            }
        );
        assert!(matches!(
            open.page,
            Some(TaskPage::History { versions: None, .. })
        ));

        assert_eq!(
            open.settle(Some(&room_task(1, &[])), false),
            Settled::Nothing
        );
        assert!(open.page.is_none());
    }
}

//! The open task's page over the list: its details or plan for reading, its history, and the
//! review of an agent's suggestion. Loading the history and a suggestion, choosing a version,
//! restoring it into the editor, and applying or discarding a suggestion; `OpenTask::settle`
//! keeps the page in step with the room. The pages are drawn in `reading.rs` and
//! `revisions_view.rs`.

use iced::Task;
use iced::widget::operation;
use schwitzer_proto::{Part, Request, Response, Revision, RoomId, Suggestion, Task as RoomTask};

use super::logic::{self, DiffLine};
use super::{App, Message, pages};
use crate::bridge::call;

/// What fills the window in place of the open task's list: its details or plan for reading, the
/// history of one part, or one of its suggestions. On the main page only, not kept over a
/// restart.
pub(super) enum TaskPage {
    Reading {
        task: u64,
        part: Part,
    },
    History {
        task: u64,
        part: Part,
        /// `None` while loading; newest first.
        versions: Option<Vec<Revision>>,
        /// The version shown unfolded with its diff.
        selected: u64,
        /// The selected version against the one before; computed on selection, never in `view`.
        diff: Vec<DiffLine>,
    },
    Suggestion {
        task: u64,
        id: u64,
        /// `None` while loading.
        loaded: Option<LoadedSuggestion>,
        /// An Apply or Discard is under way.
        busy: bool,
    },
}

pub(super) struct LoadedSuggestion {
    pub suggestion: Suggestion,
    pub title: String,
    pub text: String,
    /// The version of the part the diff was computed against.
    pub against: u64,
    pub diff: Vec<DiffLine>,
}

impl LoadedSuggestion {
    /// Recomputes the diff against the task's current text.
    pub(super) fn rediff(&mut self, task: &RoomTask) {
        let part = self.suggestion.part;
        self.against = task.version(part);
        self.diff = logic::diff_lines(
            &current_text(task, part),
            &logic::part_text(part, &self.title, &self.text),
        );
    }
}

/// The task's current text of `part`, as diffs compare it.
fn current_text(task: &RoomTask, part: Part) -> String {
    match part {
        Part::Details => logic::part_text(part, &task.title, &task.body),
        Part::Plan => logic::part_text(part, "", &task.plan),
    }
}

/// The diff of version `selected` in `versions` (newest first) against the one listed after
/// it, or against nothing when no older one is listed.
fn diff_for(part: Part, versions: &[Revision], selected: u64) -> Vec<DiffLine> {
    let Some(i) = versions.iter().position(|v| v.version == selected) else {
        return Vec::new();
    };
    let new = &versions[i];
    let old = versions
        .get(i + 1)
        .map(|p| logic::part_text(part, &p.title, &p.text))
        .unwrap_or_default();
    logic::diff_lines(&old, &logic::part_text(part, &new.title, &new.text))
}

fn top() -> Task<Message> {
    operation::snap_to(pages::BODY_ID, operation::RelativeOffset::START)
}

impl App {
    pub(super) fn history_request(&self, task: u64, part: Part) -> Task<Message> {
        let Some(room) = self.selected else {
            return Task::none();
        };
        let req = Request::History { room, task, part };
        call(self.request(room, req), move |r| {
            Message::HistoryLoaded(task, part, r)
        })
    }

    pub(super) fn open_history(&mut self, part: Part) -> Task<Message> {
        let Some((_, task)) = self.open() else {
            return Task::none();
        };
        let number = task.number;
        self.open_task.page = Some(TaskPage::History {
            task: number,
            part,
            versions: None,
            selected: task.version(part),
            diff: Vec::new(),
        });
        Task::batch([self.history_request(number, part), top()])
    }

    /// Closes the revisions page and shows `banner`: what was loading did not arrive.
    fn revisions_failed(&mut self, banner: String) {
        self.open_task.page = None;
        self.banner = Some(banner);
    }

    pub(super) fn history_loaded(
        &mut self,
        number: u64,
        loaded_part: Part,
        result: Result<Response, String>,
    ) -> Task<Message> {
        let Some(TaskPage::History {
            task,
            part,
            versions,
            selected,
            diff,
        }) = &mut self.open_task.page
        else {
            return Task::none();
        };
        if *task != number || *part != loaded_part {
            return Task::none();
        }
        match result {
            Ok(Response::History(list)) => {
                *selected = list.first().map_or(0, |v| v.version);
                *diff = diff_for(*part, &list, *selected);
                *versions = Some(list);
            }
            Ok(other) => self.revisions_failed(logic::unexpected(&other)),
            Err(e) => self.revisions_failed(e),
        }
        Task::none()
    }

    pub(super) fn select_version(&mut self, version: u64) -> Task<Message> {
        if let Some(TaskPage::History {
            part,
            versions: Some(list),
            selected,
            diff,
            ..
        }) = &mut self.open_task.page
        {
            *selected = version;
            *diff = diff_for(*part, list, version);
        }
        Task::none()
    }

    /// Puts an old version into the editor of its part; saving it makes it the newest version.
    pub(super) fn restore_version(&mut self, version: u64) -> Task<Message> {
        let Some(TaskPage::History {
            part,
            versions: Some(list),
            ..
        }) = &self.open_task.page
        else {
            return Task::none();
        };
        let Some(rev) = list.iter().find(|v| v.version == version) else {
            return Task::none();
        };
        let part = *part;
        let (title, text) = (rev.title.clone(), rev.text.clone());
        self.open_task.page = None;
        self.notify(&format!(
            "Version {version} is in the editor; Save makes it the newest version"
        ));
        match part {
            Part::Details => self.begin_task_edit(title, &text),
            Part::Plan => self.begin_plan_edit(&text),
        }
    }

    pub(super) fn review_suggestion(&mut self, id: u64) -> Task<Message> {
        let Some((state, task)) = self.open() else {
            return Task::none();
        };
        let (room, number) = (state.id, task.number);
        self.open_task.page = Some(TaskPage::Suggestion {
            task: number,
            id,
            loaded: None,
            busy: false,
        });
        let req = Request::GetSuggestion {
            room,
            task: number,
            suggestion: id,
        };
        Task::batch([
            call(self.request(room, req), move |r| {
                Message::SuggestionLoaded(id, r)
            }),
            top(),
        ])
    }

    pub(super) fn suggestion_loaded(
        &mut self,
        loaded_id: u64,
        result: Result<Response, String>,
    ) -> Task<Message> {
        let Some(TaskPage::Suggestion { id, .. }) = &self.open_task.page else {
            return Task::none();
        };
        if *id != loaded_id {
            return Task::none();
        }
        match result {
            Ok(Response::Suggestion {
                suggestion,
                title,
                text,
            }) => {
                let Some((_, task)) = self.open() else {
                    return Task::none();
                };
                let mut loaded = LoadedSuggestion {
                    suggestion,
                    title,
                    text,
                    against: 0,
                    diff: Vec::new(),
                };
                loaded.rediff(task);
                if let Some(TaskPage::Suggestion { loaded: slot, .. }) = &mut self.open_task.page {
                    *slot = Some(loaded);
                }
            }
            Ok(other) => self.revisions_failed(logic::unexpected(&other)),
            Err(e) => self.revisions_failed(e),
        }
        Task::none()
    }

    /// Sends Apply (`apply`) or Discard for the suggestion under review.
    pub(super) fn settle_suggestion(&mut self, id: u64, apply: bool) -> Task<Message> {
        let Some((room, number)) = self.open_ids() else {
            return Task::none();
        };
        let Some(TaskPage::Suggestion {
            id: shown, busy, ..
        }) = &mut self.open_task.page
        else {
            return Task::none();
        };
        if *shown != id || *busy {
            return Task::none();
        }
        *busy = true;
        if apply {
            let req = Request::ApplySuggestion {
                room,
                task: number,
                suggestion: id,
            };
            call(self.request(room, req), move |r| {
                Message::SuggestionApplied(room, number, id, r)
            })
        } else {
            let req = Request::DiscardSuggestion {
                room,
                task: number,
                suggestion: id,
            };
            call(self.request(room, req), move |r| {
                Message::SuggestionDiscarded(room, number, id, r)
            })
        }
    }

    pub(super) fn suggestion_settled(
        &mut self,
        room: RoomId,
        number: u64,
        id: u64,
        result: Result<Response, String>,
        done: &str,
    ) -> Task<Message> {
        match result {
            Ok(_) => {
                self.open_task.suggestion_settled(room, number, id);
                self.notify(done);
            }
            Err(e) => {
                self.open_task.suggestion_failed(room, number, id);
                self.banner = Some(e);
            }
        }
        Task::none()
    }
}

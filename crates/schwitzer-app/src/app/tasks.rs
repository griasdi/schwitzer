//! The task actions of the open room: propose, note an idea, pick, edit, plan, note, move,
//! priority, waits, and what each reply does to the forms and drafts. The slabs and the open
//! task are `list.rs` and `task_view.rs`.

use std::path::PathBuf;

use iced::Task;
use iced::widget::{operation, text_editor};
use schwitzer_client::ClientError;
use schwitzer_proto::{
    Decision, Priority, Request, Response, RoomId, Stage, Task as RoomTask, Work,
};

use super::list::{list_top_of, return_to, reveal, reveal_bottom};
use super::logic::{Group, OmpStart};
use super::{AcceptReturn, App, Expanded, Message, Page, TaskDraft, logic};
use crate::bridge::{call, fire};
use crate::theme::SP_2;

/// The agent name a pick claims the build with; the picker's own agent finishes it.
const PICK_AGENT: &str = "omp";

/// Focuses the title of the task editor and scrolls the open task into view.
pub(super) fn reveal_task_editor() -> Task<Message> {
    Task::batch([operation::focus("task-title"), reveal("open-task")])
}

impl App {
    /// Opens the editor of the open task's title and details with `title` and `body`.
    pub(super) fn begin_task_edit(&mut self, title: String, body: &str) -> Task<Message> {
        self.open_task.proposal_folded = false;
        self.open_task.task_draft = Some(TaskDraft {
            title,
            body: text_editor::Content::with_text(body),
        });
        reveal_task_editor()
    }

    /// Opens the editor of the open task's plan with `text`.
    pub(super) fn begin_plan_edit(&mut self, text: &str) -> Task<Message> {
        self.open_task.plan_folded = false;
        self.open_task.plan_draft = Some(text_editor::Content::with_text(text));
        reveal_bottom("plan")
    }

    pub(super) fn propose(&mut self) -> Task<Message> {
        let Some(Expanded::New { idea }) = self.open_task.expanded() else {
            return Task::none();
        };
        let Some((room, project)) = self.selected_ids() else {
            return Task::none();
        };
        let title = self.forms.proposal_title.trim();
        if title.is_empty() {
            return Task::none();
        }
        let (title, body) = (title.to_owned(), self.forms.proposal_body.text());
        let req = if idea {
            Request::AddIdea {
                room,
                project,
                title,
                body,
            }
        } else {
            Request::Propose {
                room,
                project,
                title,
                body,
                waits_for: Vec::new(),
            }
        };
        call(self.request(room, req), Message::Proposed)
    }

    pub(super) fn proposed(&mut self, result: Result<Response, String>) -> Task<Message> {
        match result {
            Ok(response) => {
                self.forms.proposal_title.clear();
                self.forms.proposal_body = text_editor::Content::new();
                if matches!(self.open_task.expanded(), Some(Expanded::New { .. })) {
                    self.open_task.close();
                }
                let idea = matches!(&response, Response::Task(t) if t.stage == Stage::Idea);
                self.notify(if idea { "Idea added" } else { "Task proposed" });
            }
            Err(e) => self.banner = Some(e),
        }
        Task::none()
    }

    /// Sends the quick idea field's text as an idea: the first line is the title, the rest the
    /// details.
    pub(super) fn note_idea(&mut self) -> Task<Message> {
        if self.noting_idea.is_some() {
            return Task::none();
        }
        let text = self.forms.quick_idea.text();
        let Some((title, body)) = logic::split_idea(&text) else {
            return Task::none();
        };
        let Some((room, project)) = self.selected_ids() else {
            return Task::none();
        };
        let req = Request::AddIdea {
            room,
            project,
            title: title.to_owned(),
            body: body.to_owned(),
        };
        let task = call(self.request(room, req), Message::IdeaNoted);
        self.noting_idea = Some(text);
        task
    }

    pub(super) fn idea_noted(&mut self, result: Result<Response, String>) -> Task<Message> {
        let sent = self.noting_idea.take();
        match result {
            Ok(response) => {
                // Text typed while the request ran stays in the field.
                if Some(self.forms.quick_idea.text()) == sent {
                    self.forms.quick_idea = text_editor::Content::new();
                }
                match response {
                    Response::Task(t) => self.notify(&format!("Idea #{} added", t.number)),
                    _ => self.notify("Idea added"),
                }
            }
            Err(e) => self.banner = Some(e),
        }
        Task::none()
    }

    /// Claims the build of an approved task for this member and hands back the room name and the
    /// claimed task for the prompt.
    pub(super) fn pick(&mut self, number: u64) -> Task<Message> {
        if self.picking.is_some() {
            return Task::none();
        }
        let Some(state) = self.selected_state() else {
            return Task::none();
        };
        let Some(task) = state.task(number) else {
            return Task::none();
        };
        if task
            .check_claim(Work::Build, &task.open_waits(&state.tasks))
            .is_err()
        {
            return Task::none();
        }
        let (room, name) = (state.id, state.name.clone());
        self.picking = Some(number);
        let client = self.client.clone();
        call(
            async move {
                let claim = Request::Claim {
                    room,
                    work: Work::Build,
                    project: None,
                    task: Some(number),
                    agent: PICK_AGENT.to_owned(),
                };
                match client.request(room, claim).await? {
                    Response::Claimed(Some(task)) => Ok((name, task)),
                    other => Err(ClientError::unexpected(&other)),
                }
            },
            Message::Picked,
        )
    }

    pub(super) fn picked(&mut self, result: Result<(String, RoomTask), String>) -> Task<Message> {
        self.picking = None;
        match result {
            Ok((room, task)) => match &task.claim {
                Some(claim) => {
                    let prompt = logic::pick_prompt(&room, &task, &claim.token);
                    self.notify(&format!("#{} is yours, prompt copied", task.number));
                    return iced::clipboard::write(prompt);
                }
                None => self.banner = Some("The claim came back empty".to_owned()),
            },
            Err(e) => self.banner = Some(e),
        }
        Task::none()
    }

    pub(super) fn save_task(&mut self) -> Task<Message> {
        let (Some((state, task)), Some(draft)) = (self.open(), &self.open_task.task_draft) else {
            return Task::none();
        };
        if draft.title.trim().is_empty() {
            return Task::none();
        }
        let (room, number) = (state.id, task.number);
        let req = Request::EditTask {
            room,
            task: number,
            title: draft.title.clone(),
            body: draft.body.text(),
            plan: task.plan.clone(),
        };
        call(self.request(room, req), move |r| {
            Message::TaskSaved(room, number, r)
        })
    }

    /// Writes the open idea up into a proposal with the draft's title and body.
    pub(super) fn propose_idea(&self) -> Task<Message> {
        let (Some((state, task)), Some(draft)) = (self.open(), &self.open_task.task_draft) else {
            return Task::none();
        };
        if task.stage != Stage::Idea || draft.title.trim().is_empty() {
            return Task::none();
        }
        let (room, number) = (state.id, task.number);
        let req = Request::ProposeIdea {
            room,
            task: number,
            title: draft.title.clone(),
            body: draft.body.text(),
            waits_for: Vec::new(),
        };
        call(self.request(room, req), move |r| {
            Message::TaskSaved(room, number, r)
        })
    }

    pub(super) fn task_saved(
        &mut self,
        room: RoomId,
        number: u64,
        result: Result<Response, String>,
    ) -> Task<Message> {
        match result {
            Ok(_) => self.open_task.task_saved(room, number),
            Err(e) => self.banner = Some(e),
        }
        Task::none()
    }

    pub(super) fn save_plan(&self) -> Task<Message> {
        let (Some((state, task)), Some(draft)) = (self.open(), &self.open_task.plan_draft) else {
            return Task::none();
        };
        let (room, number) = (state.id, task.number);
        let req = Request::EditTask {
            room,
            task: number,
            title: task.title.clone(),
            body: task.body.clone(),
            plan: draft.text(),
        };
        call(self.request(room, req), move |r| {
            Message::PlanSaved(room, number, r)
        })
    }

    pub(super) fn plan_saved(
        &mut self,
        room: RoomId,
        number: u64,
        result: Result<Response, String>,
    ) -> Task<Message> {
        match result {
            Ok(_) => self.open_task.plan_saved(room, number),
            Err(e) => self.banner = Some(e),
        }
        Task::none()
    }

    pub(super) fn add_note(&mut self) -> Task<Message> {
        let Some((room, task)) = self.open_ids() else {
            return Task::none();
        };
        let text = self.open_task.note.trim();
        if text.is_empty() {
            return Task::none();
        }
        let req = Request::AddNote {
            room,
            task,
            text: text.to_owned(),
            agent: None,
        };
        call(self.request(room, req), move |r| {
            Message::NoteAdded(room, task, r)
        })
    }

    pub(super) fn note_added(
        &mut self,
        room: RoomId,
        number: u64,
        result: Result<Response, String>,
    ) -> Task<Message> {
        match result {
            Ok(_) => self.open_task.note_added(room, number),
            Err(e) => self.banner = Some(e),
        }
        Task::none()
    }

    pub(super) fn move_task(&self, project: u64) -> Task<Message> {
        let Some((state, task)) = self.open() else {
            return Task::none();
        };
        if task.project == project {
            return Task::none();
        }
        let room = state.id;
        let req = Request::MoveTask {
            room,
            task: task.number,
            project,
        };
        call(self.request(room, req), Message::TaskMoved)
    }

    pub(super) fn task_moved(&mut self, result: Result<Response, String>) -> Task<Message> {
        match result {
            Ok(Response::Task(task)) => {
                let target = self
                    .selected_state()
                    .and_then(|s| s.projects.iter().find(|p| p.id == task.project))
                    .map_or_else(|| format!("#{}", task.project), |p| p.name.clone());
                if self.open_task.task().is_some_and(|(_, n)| n == task.number) {
                    self.open_task.close();
                }
                self.notify(&format!("#{} moved to {target}", task.number));
            }
            Ok(other) => self.banner = Some(logic::unexpected(&other)),
            Err(e) => self.banner = Some(e),
        }
        Task::none()
    }

    pub(super) fn set_priority(&self, priority: Priority) -> Task<Message> {
        match self.open_ids() {
            Some((room, task)) => fire(self.request(
                room,
                Request::SetPriority {
                    room,
                    task,
                    priority,
                },
            )),
            None => Task::none(),
        }
    }

    /// Sends the open task's waits after `edit`, when that changes them.
    pub(super) fn set_waits(&self, edit: impl FnOnce(&mut Vec<u64>)) -> Task<Message> {
        let Some((state, task)) = self.open() else {
            return Task::none();
        };
        let mut waits_for = task.waits_for.clone();
        edit(&mut waits_for);
        waits_for.sort_unstable();
        waits_for.dedup();
        if waits_for == task.waits_for {
            return Task::none();
        }
        let room = state.id;
        fire(self.request(
            room,
            Request::SetWaits {
                room,
                task: task.number,
                waits_for,
            },
        ))
    }

    pub(super) fn decide(&self, number: u64, decision: Decision) -> Task<Message> {
        match self.task_ids(number) {
            Some((room, task)) => fire(self.request(
                room,
                Request::Decide {
                    room,
                    task,
                    decision,
                },
            )),
            None => Task::none(),
        }
    }

    pub(super) fn vote(&self, number: u64, up: bool) -> Task<Message> {
        match self.task_ids(number) {
            Some((room, task)) => fire(self.request(room, Request::Vote { room, task, up })),
            None => Task::none(),
        }
    }

    /// Accept on the open proposal: closes it, measures where its slab stands, then sends the
    /// decision; once the task has moved, `return_after_accept` puts the list back.
    pub(super) fn accept_open(&mut self, number: u64) -> Task<Message> {
        let Some((room, project, anchor)) = self.selected_state().and_then(|state| {
            let task = state.task(number)?;
            let proposals = logic::tasks_in(state, task.project, Group::Proposals);
            let anchor = logic::return_anchor(&proposals, number)?;
            Some((state.id, task.project, anchor))
        }) else {
            return self.decide(number, Decision::Accept);
        };
        self.accept_return = Some(AcceptReturn {
            room,
            project,
            task: number,
            anchor,
            dy: None,
        });
        self.open_task.close();
        list_top_of(format!("task-{number}")).map(move |dy| Message::AcceptPlaced(number, dy))
    }

    /// The omp command that starts `start` for a task of `project` in room `room`, in the first
    /// repo this member linked to that project; `None` without one (a resume needs none).
    pub(super) fn omp_command(
        &self,
        room: RoomId,
        project: u64,
        start: &OmpStart,
    ) -> Option<String> {
        let repo = self
            .settings
            .project_repos(&room, project)
            .first()
            .map(PathBuf::as_path);
        logic::omp_command(start, repo, cfg!(windows))
    }

    /// "Copy omp command" on the open task.
    pub(super) fn copy_command(&mut self) -> Task<Message> {
        let command = {
            let Some((state, task)) = self.open() else {
                return Task::none();
            };
            logic::omp_start(state, task, self.client.member(), &self.local_sessions)
                .and_then(|start| self.omp_command(state.id, task.project, &start))
        };
        let Some(command) = command else {
            return Task::none();
        };
        self.notify("omp command copied");
        iced::clipboard::write(command)
    }

    /// "Accept & copy omp command" on the open proposal: accepts it like Accept and copies the
    /// command that plans it.
    pub(super) fn accept_and_copy(&mut self, number: u64) -> Task<Message> {
        let command = self.selected_state().and_then(|state| {
            let task = state.task(number).filter(|t| t.stage == Stage::Proposed)?;
            self.omp_command(state.id, task.project, &OmpStart::Plan(number))
        });
        let Some(command) = command else {
            return Task::none();
        };
        self.notify("Accepted, omp command copied");
        Task::batch([iced::clipboard::write(command), self.accept_open(number)])
    }

    /// Scrolls the list back to where the accepted proposal stood, once room `room` shows it
    /// out of Proposals and the user still looks at its project's list.
    pub(super) fn return_after_accept(&mut self, room: RoomId) -> Task<Message> {
        let Some(r) = self.accept_return.as_ref().filter(|r| r.room == room) else {
            return Task::none();
        };
        let proposed = self.rooms.state(room).is_some_and(|s| {
            s.tasks
                .iter()
                .any(|t| t.number == r.task && t.stage == Stage::Proposed)
        });
        if proposed {
            return Task::none();
        }
        let Some(r) = self.accept_return.take() else {
            return Task::none();
        };
        let here = self.selected == Some(room)
            && self.page == Page::Main
            && self.open_task.expanded().is_none()
            && self.selected_project().map(|p| p.id) == Some(r.project);
        if here {
            return_to(r.anchor, r.dy.unwrap_or(SP_2))
        } else {
            Task::none()
        }
    }

    pub(super) fn unclaim(&self, number: u64) -> Task<Message> {
        match self.task_ids(number) {
            Some((room, task)) => fire(self.request(
                room,
                Request::Unclaim {
                    room,
                    task,
                    note: String::new(),
                },
            )),
            None => Task::none(),
        }
    }

    pub(super) fn open_ids(&self) -> Option<(RoomId, u64)> {
        self.open().map(|(state, task)| (state.id, task.number))
    }

    /// The selected room's id with task `number`, for the buttons on a slab.
    fn task_ids(&self, number: u64) -> Option<(RoomId, u64)> {
        self.selected_state().map(|s| (s.id, number))
    }
}

//! What omp may decide, and this member's fast lanes that widen it. Approving a plan and sending
//! one back work from omp everywhere; every other decision and settling a suggestion need the
//! fast lane of the task or of its project. Decisions in the app's own UI never pass here: they
//! are the human's.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use schwitzer_proto::{Decision, RoomId, Task};

use crate::settings::Lanes;

/// What omp asks to do on a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmpAction {
    Decide(Decision),
    /// Applying or discarding a suggestion.
    Settle,
}

/// Approving a plan and sending one back work from omp everywhere; every other decision and
/// settling a suggestion (applying is no approval) need the fast lane.
pub fn needs_lane(action: OmpAction) -> bool {
    !matches!(
        action,
        OmpAction::Decide(Decision::Approve | Decision::Replan)
    )
}

/// A decision that waits for a human: a proposal, a plan to approve, or a suggestion on an open
/// task.
pub fn waits_for_human(task: &Task) -> bool {
    task.allows(Decision::Accept)
        || task.allows(Decision::Approve)
        || (task.is_open() && !task.suggestions.is_empty())
}

/// A task that enters the fast lane is accepted at once when this is true.
pub fn entering_accepts(task: &Task) -> bool {
    task.allows(Decision::Accept)
}

/// This member's [`Lanes`], the one live copy: the app's switches and the MCP tools change and
/// read it here, and `App::save_settings` writes it into the settings.
#[derive(Clone, Default)]
pub struct FastLane(Arc<Mutex<Lanes>>);

impl FastLane {
    /// A copy holding `lanes`.
    pub fn new(lanes: Lanes) -> Self {
        Self(Arc::new(Mutex::new(lanes)))
    }

    fn lanes(&self) -> MutexGuard<'_, Lanes> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Applies `change` to the lanes and returns what it returns.
    pub fn change<R>(&self, change: impl FnOnce(&mut Lanes) -> R) -> R {
        change(&mut self.lanes())
    }

    /// The lanes as they are now, for the settings file.
    pub fn snapshot(&self) -> Lanes {
        self.lanes().clone()
    }

    /// Whether the fast lane of `project` in `room` is on.
    pub fn project(&self, room: &RoomId, project: u64) -> bool {
        self.lanes().project(room, project)
    }

    /// Whether task `task` of `room` is in the fast lane.
    pub fn task(&self, room: &RoomId, task: u64) -> bool {
        self.lanes().task(room, task)
    }

    /// Whether task `number` of `room` is in a lane, see [`Lanes::covers`].
    pub fn covers(&self, room: &RoomId, number: u64, project: Option<u64>) -> bool {
        self.lanes().covers(room, number, project)
    }

    /// Whether omp may do `action` on task `number` of `room` (its project when the client
    /// knows it).
    pub fn permits(
        &self,
        room: &RoomId,
        number: u64,
        project: Option<u64>,
        action: OmpAction,
    ) -> bool {
        !needs_lane(action) || self.covers(room, number, project)
    }
}

#[cfg(test)]
mod tests {
    use schwitzer_proto::{MemberId, Part, Priority, Stage, Suggestion};

    use super::*;

    const ROOM: RoomId = RoomId([1; 32]);

    fn task(stage: Stage, plan: &str) -> Task {
        Task {
            number: 1,
            project: 1,
            title: "task".into(),
            body: String::new(),
            plan: plan.into(),
            stage,
            priority: Priority::Normal,
            author: MemberId([1; 32]),
            created_ms: 0,
            updated_ms: 0,
            claim: None,
            notes: Vec::new(),
            waits_for: Vec::new(),
            details_version: 1,
            plan_version: 0,
            suggestions: Vec::new(),
            annotations: Vec::new(),
            votes: Vec::new(),
        }
    }

    #[test]
    fn approve_and_replan_need_no_lane_and_everything_else_does() {
        let lanes = FastLane::default();
        for decision in [Decision::Approve, Decision::Replan] {
            assert!(lanes.permits(&ROOM, 1, Some(1), OmpAction::Decide(decision)));
        }
        for action in [
            OmpAction::Decide(Decision::Accept),
            OmpAction::Decide(Decision::Reject),
            OmpAction::Decide(Decision::Reopen),
            OmpAction::Decide(Decision::MarkPlanned),
            OmpAction::Decide(Decision::MarkDone),
            OmpAction::Settle,
        ] {
            assert!(!lanes.permits(&ROOM, 1, Some(1), action), "{action:?}");
        }
        lanes.change(|l| l.set_task(&ROOM, 1, true));
        assert!(lanes.permits(&ROOM, 1, None, OmpAction::Settle));
    }

    #[test]
    fn a_project_lane_covers_its_known_tasks_only() {
        let lanes = FastLane::default();
        lanes.change(|l| l.set_project(&ROOM, 2, true));
        let accept = OmpAction::Decide(Decision::Accept);
        assert!(lanes.permits(&ROOM, 5, Some(2), accept));
        assert!(!lanes.permits(&ROOM, 5, Some(1), accept));
        // Unknown to the client: only the task's own flag counts.
        assert!(!lanes.permits(&ROOM, 5, None, accept));
        lanes.change(|l| l.set_task(&ROOM, 5, true));
        assert!(lanes.permits(&ROOM, 5, None, accept));
    }

    #[test]
    fn what_waits_for_a_human() {
        assert!(waits_for_human(&task(Stage::Proposed, "")));
        assert!(waits_for_human(&task(Stage::Planned, "plan")));
        assert!(!waits_for_human(&task(Stage::Planned, "")));
        assert!(!waits_for_human(&task(Stage::Accepted, "")));
        let mut suggested = task(Stage::Ready, "plan");
        suggested.suggestions.push(Suggestion {
            id: 1,
            part: Part::Plan,
            version: 1,
            author: MemberId([2; 32]),
            agent: None,
            note: String::new(),
            at_ms: 0,
        });
        assert!(waits_for_human(&suggested));
        suggested.stage = Stage::Done;
        assert!(!waits_for_human(&suggested));
        assert!(entering_accepts(&task(Stage::Proposed, "")));
        assert!(!entering_accepts(&task(Stage::Accepted, "")));
    }
}

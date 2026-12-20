//! The task lifecycle: which decisions, claims, plan hand-ins, finishes and unclaims a task
//! allows right now. The server applies it; the app, its MCP tools and the omp plugin ask it.

use crate::{ApiError, Claim, Decision, MemberId, Stage, Task, Work};

/// What a decision does to a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transition {
    /// The stage the task moves to.
    pub stage: Stage,
    /// Whether its claim ends: Reject, MarkPlanned and MarkDone end it.
    pub clears_claim: bool,
}

impl Work {
    /// The stage a claim for this work takes the task from: Plan from Accepted, Build from Ready.
    pub fn stage(self) -> Stage {
        match self {
            Work::Plan => Stage::Accepted,
            Work::Build => Stage::Ready,
        }
    }
}

impl Task {
    /// What `decision` does to the task, or the error for an illegal combination:
    /// `WrongStage`, or `Invalid` when approving or handing in an empty plan.
    pub fn transition(&self, decision: Decision) -> Result<Transition, ApiError> {
        let wrong = || ApiError::WrongStage(self.stage);
        let empty = || ApiError::Invalid("plan is empty".into());
        let stage = match (decision, self.stage) {
            (Decision::Accept, Stage::Proposed) => Stage::Accepted,
            (
                Decision::Reject,
                Stage::Idea | Stage::Proposed | Stage::Accepted | Stage::Planned,
            ) => Stage::Rejected,
            (Decision::Approve, Stage::Planned) if !self.has_plan() => return Err(empty()),
            (Decision::Approve, Stage::Planned) => Stage::Ready,
            (Decision::Replan, Stage::Planned) => Stage::Accepted,
            (Decision::Replan, Stage::Ready) if self.claim.is_none() => Stage::Accepted,
            (Decision::Reopen, Stage::Rejected | Stage::Done) => Stage::Proposed,
            (Decision::MarkPlanned, Stage::Accepted) if !self.has_plan() => return Err(empty()),
            (Decision::MarkPlanned, Stage::Accepted) => Stage::Planned,
            (Decision::MarkDone, Stage::Ready) => Stage::Done,
            _ => return Err(wrong()),
        };
        Ok(Transition {
            stage,
            clears_claim: matches!(
                decision,
                Decision::Reject | Decision::MarkPlanned | Decision::MarkDone
            ),
        })
    }

    /// Whether [`Task::transition`] accepts `decision` right now.
    pub fn allows(&self, decision: Decision) -> bool {
        self.transition(decision).is_ok()
    }

    /// The decisions [`Task::transition`] accepts right now, in button order.
    pub fn legal_decisions(&self) -> Vec<Decision> {
        const BUTTON_ORDER: [Decision; 7] = [
            Decision::Accept,
            Decision::MarkPlanned,
            Decision::Approve,
            Decision::Replan,
            Decision::MarkDone,
            Decision::Reject,
            Decision::Reopen,
        ];
        BUTTON_ORDER
            .into_iter()
            .filter(|d| self.allows(*d))
            .collect()
    }

    /// Whether a claim for `work` would succeed now. `open_waits` is [`Task::open_waits`] of
    /// the room, or the store's equivalent. In this order: `WrongStage` outside the stage of
    /// `work`, `Claimed` while claimed, and `Waiting` for the first open wait of a build.
    pub fn check_claim(&self, work: Work, open_waits: &[u64]) -> Result<(), ApiError> {
        if self.stage != work.stage() {
            return Err(ApiError::WrongStage(self.stage));
        }
        if self.claim.is_some() {
            return Err(ApiError::Claimed);
        }
        if work == Work::Build
            && let Some(first) = open_waits.first()
        {
            return Err(ApiError::Waiting(*first));
        }
        Ok(())
    }

    /// Whether the task is in the stage of `work` and unclaimed, waits aside.
    pub fn awaits(&self, work: Work) -> bool {
        self.check_claim(work, &[]).is_ok()
    }

    /// Who may hand in a plan: anyone for `Planned` (a refinement); for `Accepted` only
    /// `member` holding a Plan claim, else `NotYourClaim`; any other stage is `WrongStage`.
    pub fn check_submit_plan(&self, member: &MemberId) -> Result<(), ApiError> {
        match self.stage {
            Stage::Planned => Ok(()),
            Stage::Accepted => {
                let mine = self
                    .claim
                    .as_ref()
                    .is_some_and(|c| c.work == Work::Plan && c.member == *member);
                if mine {
                    Ok(())
                } else {
                    Err(ApiError::NotYourClaim)
                }
            }
            stage => Err(ApiError::WrongStage(stage)),
        }
    }

    /// The Build claim of `member` on a `Ready` task, which only its builder may finish:
    /// `WrongStage` outside `Ready`, else `NotYourClaim`.
    pub fn check_finish(&self, member: &MemberId) -> Result<&Claim, ApiError> {
        if self.stage != Stage::Ready {
            return Err(ApiError::WrongStage(self.stage));
        }
        self.claim
            .as_ref()
            .filter(|c| c.work == Work::Build && c.member == *member)
            .ok_or(ApiError::NotYourClaim)
    }

    /// The claim, or `Invalid("not claimed")`.
    pub fn check_unclaim(&self) -> Result<&Claim, ApiError> {
        self.claim
            .as_ref()
            .ok_or_else(|| ApiError::Invalid("not claimed".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClaimToken, Priority};

    fn task(stage: Stage, plan: &str, claim: Option<Claim>) -> Task {
        Task {
            number: 1,
            project: 1,
            title: "task".to_owned(),
            body: String::new(),
            plan: plan.to_owned(),
            stage,
            priority: Priority::Normal,
            author: MemberId([1; 32]),
            created_ms: 0,
            updated_ms: 0,
            claim,
            notes: Vec::new(),
            waits_for: Vec::new(),
            details_version: 1,
            plan_version: 0,
            suggestions: Vec::new(),
            annotations: Vec::new(),
            votes: Vec::new(),
        }
    }

    fn claim_of(member: u8, work: Work) -> Claim {
        Claim {
            member: MemberId([member; 32]),
            agent: "agent".to_owned(),
            work,
            since_ms: 0,
            token: ClaimToken([1; 16]),
        }
    }

    fn build_claim() -> Claim {
        claim_of(1, Work::Build)
    }

    #[test]
    fn legal_decisions_are_the_ones_transition_accepts() {
        assert_eq!(
            task(Stage::Idea, "", None).legal_decisions(),
            [Decision::Reject]
        );
        assert_eq!(
            task(Stage::Proposed, "", None).legal_decisions(),
            [Decision::Accept, Decision::Reject]
        );
        assert_eq!(
            task(Stage::Accepted, "", None).legal_decisions(),
            [Decision::Reject]
        );
        assert_eq!(
            task(Stage::Accepted, "Do it", None).legal_decisions(),
            [Decision::MarkPlanned, Decision::Reject]
        );
        assert_eq!(
            task(Stage::Planned, "", None).legal_decisions(),
            [Decision::Replan, Decision::Reject]
        );
        assert_eq!(
            task(Stage::Planned, "Do it", None).legal_decisions(),
            [Decision::Approve, Decision::Replan, Decision::Reject]
        );
        assert_eq!(
            task(Stage::Ready, "Do it", None).legal_decisions(),
            [Decision::Replan, Decision::MarkDone]
        );
        assert_eq!(
            task(Stage::Ready, "Do it", Some(build_claim())).legal_decisions(),
            [Decision::MarkDone]
        );
        assert_eq!(
            task(Stage::Done, "", None).legal_decisions(),
            [Decision::Reopen]
        );
        assert_eq!(
            task(Stage::Rejected, "", None).legal_decisions(),
            [Decision::Reopen]
        );
        assert_eq!(
            task(Stage::Planned, "Do it", None)
                .transition(Decision::Approve)
                .map(|t| t.stage),
            Ok(Stage::Ready)
        );
    }

    #[test]
    fn an_empty_plan_is_invalid_and_a_wrong_stage_names_the_stage() {
        assert_eq!(
            task(Stage::Planned, " ", None).transition(Decision::Approve),
            Err(ApiError::Invalid("plan is empty".into()))
        );
        assert_eq!(
            task(Stage::Done, "", None).transition(Decision::Accept),
            Err(ApiError::WrongStage(Stage::Done))
        );
    }

    #[test]
    fn illegal_decisions_are_wrong_stage() {
        use Decision::*;
        use Stage::*;
        let illegal = [
            (Idea, Accept),
            (Idea, Approve),
            (Idea, Replan),
            (Idea, Reopen),
            (Proposed, Approve),
            (Proposed, Replan),
            (Proposed, Reopen),
            (Accepted, Accept),
            (Accepted, Approve),
            (Accepted, Replan),
            (Accepted, Reopen),
            (Planned, Accept),
            (Planned, Reopen),
            (Ready, Accept),
            (Ready, Reject),
            (Ready, Approve),
            (Ready, Reopen),
            (Idea, MarkPlanned),
            (Proposed, MarkPlanned),
            (Planned, MarkPlanned),
            (Ready, MarkPlanned),
            (Idea, MarkDone),
            (Proposed, MarkDone),
            (Accepted, MarkDone),
            (Planned, MarkDone),
        ];
        for (from, decision) in illegal {
            let plan = if matches!(from, Planned | Ready) {
                "plan"
            } else {
                ""
            };
            assert_eq!(
                task(from, plan, None).transition(decision),
                Err(ApiError::WrongStage(from)),
                "{decision:?} from {from:?}"
            );
        }
    }

    #[test]
    fn transition_clears_the_claim_only_for_reject_mark_planned_and_mark_done() {
        let clears = |stage, decision| {
            task(stage, "plan", None)
                .transition(decision)
                .unwrap()
                .clears_claim
        };
        assert!(clears(Stage::Accepted, Decision::Reject));
        assert!(clears(Stage::Accepted, Decision::MarkPlanned));
        assert!(clears(Stage::Ready, Decision::MarkDone));
        assert!(!clears(Stage::Proposed, Decision::Accept));
        assert!(!clears(Stage::Planned, Decision::Approve));
        assert!(!clears(Stage::Planned, Decision::Replan));
        assert!(!clears(Stage::Ready, Decision::Replan));
        assert!(!clears(Stage::Done, Decision::Reopen));
    }

    #[test]
    fn a_claim_checks_stage_then_claim_then_waits() {
        assert_eq!(
            task(Stage::Accepted, "", None).check_claim(Work::Build, &[]),
            Err(ApiError::WrongStage(Stage::Accepted))
        );
        assert_eq!(
            task(Stage::Accepted, "", Some(claim_of(2, Work::Plan))).check_claim(Work::Plan, &[]),
            Err(ApiError::Claimed)
        );
        assert_eq!(
            task(Stage::Ready, "plan", None).check_claim(Work::Build, &[3, 5]),
            Err(ApiError::Waiting(3))
        );
        assert_eq!(
            task(Stage::Accepted, "", None).check_claim(Work::Plan, &[3]),
            Ok(())
        );
        assert!(task(Stage::Ready, "plan", None).awaits(Work::Build));
        assert!(!task(Stage::Ready, "plan", Some(build_claim())).awaits(Work::Build));
    }

    #[test]
    fn only_the_planner_hands_in_an_accepted_plan_and_anyone_refines_a_planned_one() {
        let me = MemberId([2; 32]);
        let other = MemberId([3; 32]);
        let planning = task(Stage::Accepted, "", Some(claim_of(2, Work::Plan)));
        assert_eq!(planning.check_submit_plan(&me), Ok(()));
        assert_eq!(
            planning.check_submit_plan(&other),
            Err(ApiError::NotYourClaim)
        );
        assert_eq!(
            task(Stage::Accepted, "", None).check_submit_plan(&me),
            Err(ApiError::NotYourClaim)
        );
        assert_eq!(
            task(Stage::Planned, "plan", None).check_submit_plan(&other),
            Ok(())
        );
        assert_eq!(
            task(Stage::Ready, "plan", None).check_submit_plan(&me),
            Err(ApiError::WrongStage(Stage::Ready))
        );
    }

    #[test]
    fn only_the_builder_finishes_and_unclaim_needs_a_claim() {
        let me = MemberId([2; 32]);
        let building = task(Stage::Ready, "plan", Some(claim_of(2, Work::Build)));
        assert_eq!(building.check_finish(&me), Ok(&claim_of(2, Work::Build)));
        assert_eq!(
            building.check_finish(&MemberId([3; 32])),
            Err(ApiError::NotYourClaim)
        );
        assert_eq!(
            task(Stage::Accepted, "", Some(claim_of(2, Work::Plan))).check_finish(&me),
            Err(ApiError::WrongStage(Stage::Accepted))
        );
        assert_eq!(building.check_unclaim(), Ok(&claim_of(2, Work::Build)));
        assert_eq!(
            task(Stage::Ready, "plan", None).check_unclaim(),
            Err(ApiError::Invalid("not claimed".into()))
        );
    }
}

//! This member's fast lanes: the switches on a project and on a task, and the one place that
//! changes them.

use iced::Task;
use schwitzer_proto::Decision;

use super::{App, Message};
use crate::lanes;

impl App {
    /// Puts the selected project into the fast lane or takes it out.
    pub(super) fn set_project_fast_lane(&mut self, on: bool) -> Task<Message> {
        if let Some((room, project)) = self.selected_ids() {
            self.fast_lane
                .change(|lanes| lanes.set_project(&room, project, on));
            self.save_settings();
        }
        Task::none()
    }

    /// Flips the fast lane of task `number` of the selected room; a proposal that enters it is
    /// accepted at once.
    pub(super) fn toggle_task_fast_lane(&mut self, number: u64) -> Task<Message> {
        let Some(room) = self.selected else {
            return Task::none();
        };
        let on = !self.fast_lane.task(&room, number);
        self.fast_lane
            .change(|lanes| lanes.set_task(&room, number, on));
        self.save_settings();
        let accepts = on
            && self
                .selected_state()
                .and_then(|s| s.task(number))
                .is_some_and(lanes::entering_accepts);
        if accepts {
            Task::done(Message::Decide(number, Decision::Accept))
        } else {
            Task::none()
        }
    }
}

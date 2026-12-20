//! The room states of every server, folded from the events of their streams. Plain data:
//! no connection and no runtime, so it is tested on its own.

use std::collections::{HashMap, HashSet};

use schwitzer_proto::{Event, Member, Project, RoomId, RoomState, ServerAddr, Task};

/// The state of a room and the server it lives on.
pub(crate) struct Entry {
    pub server: ServerAddr,
    pub state: RoomState,
}

/// What one event changed.
pub(crate) struct Change {
    pub room: RoomId,
    /// Room or Debug event: the debug inbox must follow.
    pub debug: bool,
}

/// The room states of every server, as their event streams left them.
#[derive(Default)]
pub(crate) struct RoomStates {
    rooms: HashMap<RoomId, Entry>,
    /// Per server whose backlog is being collected, the rooms it listed so far.
    backlog: HashMap<ServerAddr, HashSet<RoomId>>,
}

impl RoomStates {
    /// A new event stream of `server` starts: its backlog is collected anew.
    pub fn begin_backlog(&mut self, server: &ServerAddr) {
        self.backlog.insert(server.clone(), HashSet::new());
    }

    /// Applies Room, Task, Member, Sessions, Project, ProjectDeleted and Debug. `None` for an
    /// unknown room, and for Ready, Left, Release, DebugLog and DebugInstruction, which carry
    /// no room state. A Room event during a backlog is recorded as seen.
    pub fn apply(&mut self, server: &ServerAddr, event: Event) -> Option<Change> {
        let (room, debug) = match event {
            Event::Ready
            | Event::Left { .. }
            | Event::Release { .. }
            | Event::DebugLog { .. }
            | Event::DebugInstruction { .. } => return None,
            Event::Room(state) => {
                let room = state.id;
                if let Some(seen) = self.backlog.get_mut(server) {
                    seen.insert(room);
                }
                self.rooms.insert(
                    room,
                    Entry {
                        server: server.clone(),
                        state,
                    },
                );
                (room, true)
            }
            Event::Debug { room, session } => {
                self.update(room, |state| state.debug = session)?;
                (room, true)
            }
            Event::Task { room, task } => {
                self.update(room, |state| upsert_task(state, task))?;
                (room, false)
            }
            Event::Member { room, member } => {
                self.update(room, |state| upsert_member(state, member))?;
                (room, false)
            }
            Event::Sessions {
                room,
                member,
                sessions,
            } => {
                self.update(room, |state| {
                    state.sessions.retain(|(id, _)| *id != member);
                    if !sessions.is_empty() {
                        state.sessions.push((member, sessions));
                    }
                })?;
                (room, false)
            }
            Event::Project { room, project } => {
                self.update(room, |state| upsert_project(state, project))?;
                (room, false)
            }
            Event::ProjectDeleted { room, project } => {
                self.update(room, |state| state.projects.retain(|p| p.id != project))?;
                (room, false)
            }
        };
        Some(Change { room, debug })
    }

    /// `server`'s backlog is complete (Ready): removes its rooms the backlog lacked, returns
    /// them, and stops collecting.
    pub fn end_backlog(&mut self, server: &ServerAddr) -> Vec<RoomId> {
        let seen = self.backlog.remove(server).unwrap_or_default();
        let stale: Vec<RoomId> = self
            .rooms
            .iter()
            .filter(|(id, entry)| entry.server == *server && !seen.contains(id))
            .map(|(id, _)| *id)
            .collect();
        for room in &stale {
            self.rooms.remove(room);
        }
        stale
    }

    /// Forgets `room`; whether it was known.
    pub fn remove(&mut self, room: RoomId) -> bool {
        self.rooms.remove(&room).is_some()
    }

    pub fn state(&self, room: RoomId) -> Option<&RoomState> {
        self.rooms.get(&room).map(|entry| &entry.state)
    }

    /// The rooms that live on `server`.
    pub fn of_server<'a>(
        &'a self,
        server: &'a ServerAddr,
    ) -> impl Iterator<Item = (RoomId, &'a RoomState)> + 'a {
        self.rooms
            .iter()
            .filter(move |(_, entry)| entry.server == *server)
            .map(|(room, entry)| (*room, &entry.state))
    }

    /// Runs `change` on the state of `room`; `None` when the room is not known.
    fn update(&mut self, room: RoomId, change: impl FnOnce(&mut RoomState)) -> Option<()> {
        change(&mut self.rooms.get_mut(&room)?.state);
        Some(())
    }
}

/// Keeps the tasks ordered by number.
fn upsert_task(state: &mut RoomState, task: Task) {
    match state.tasks.binary_search_by_key(&task.number, |t| t.number) {
        Ok(i) => state.tasks[i] = task,
        Err(i) => state.tasks.insert(i, task),
    }
}

/// Keeps the projects ordered by id.
fn upsert_project(state: &mut RoomState, project: Project) {
    match state.projects.binary_search_by_key(&project.id, |p| p.id) {
        Ok(i) => state.projects[i] = project,
        Err(i) => state.projects.insert(i, project),
    }
}

fn upsert_member(state: &mut RoomState, member: Member) {
    match state.members.iter_mut().find(|m| m.id == member.id) {
        Some(existing) => *existing = member,
        None => state.members.push(member),
    }
}

#[cfg(test)]
mod tests {
    use schwitzer_proto::{MemberId, Priority, SessionInfo, Stage};

    use super::*;

    fn server(n: u8) -> ServerAddr {
        format!(
            "weida://sha256:{}@127.0.0.1:1",
            format!("{n:02x}").repeat(32)
        )
        .parse()
        .unwrap()
    }

    fn room(n: u8) -> RoomState {
        RoomState {
            id: RoomId([n; 32]),
            name: format!("room {n}"),
            projects: Vec::new(),
            members: Vec::new(),
            tasks: Vec::new(),
            sessions: Vec::new(),
            debug: None,
        }
    }

    fn task(number: u64, title: &str) -> Task {
        Task {
            number,
            project: 1,
            title: title.into(),
            body: String::new(),
            plan: String::new(),
            stage: Stage::Proposed,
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

    fn session(id: &str) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            title: String::new(),
            project: String::new(),
            model: String::new(),
            started_ms: 0,
            active_ms: 0,
            tokens: 0,
            task: None,
            projects: Vec::new(),
        }
    }

    #[test]
    fn task_events_keep_tasks_ordered_and_replace_by_number() {
        let s = server(1);
        let mut rooms = RoomStates::default();
        let id = RoomId([1; 32]);
        rooms.apply(&s, Event::Room(room(1)));
        for (n, title) in [(3, "c"), (1, "a"), (2, "b"), (3, "c2")] {
            let change = rooms.apply(
                &s,
                Event::Task {
                    room: id,
                    task: task(n, title),
                },
            );
            assert!(change.is_some_and(|c| c.room == id));
        }
        let tasks = &rooms.state(id).unwrap().tasks;
        let seen: Vec<_> = tasks.iter().map(|t| (t.number, t.title.as_str())).collect();
        assert_eq!(seen, [(1, "a"), (2, "b"), (3, "c2")]);
    }

    #[test]
    fn events_for_an_unknown_room_change_nothing() {
        let s = server(1);
        let mut rooms = RoomStates::default();
        let id = RoomId([9; 32]);
        let change = rooms.apply(
            &s,
            Event::Task {
                room: id,
                task: task(1, "a"),
            },
        );
        assert!(change.is_none());
        assert!(rooms.state(id).is_none());
    }

    #[test]
    fn a_backlog_drops_the_rooms_it_lacks_and_only_of_its_server() {
        let (s1, s2) = (server(1), server(2));
        let mut rooms = RoomStates::default();
        for (s, n) in [(&s1, 1), (&s1, 2), (&s2, 3)] {
            rooms.apply(s, Event::Room(room(n)));
        }
        rooms.begin_backlog(&s1);
        rooms.apply(&s1, Event::Room(room(1)));
        assert_eq!(rooms.end_backlog(&s1), [RoomId([2; 32])]);
        assert!(rooms.state(RoomId([1; 32])).is_some());
        assert!(rooms.state(RoomId([2; 32])).is_none());
        assert!(rooms.state(RoomId([3; 32])).is_some());
        assert_eq!(rooms.of_server(&s1).count(), 1);
    }

    #[test]
    fn sessions_replace_a_members_list_and_an_empty_one_removes_it() {
        let s = server(1);
        let mut rooms = RoomStates::default();
        let id = RoomId([1; 32]);
        let member = MemberId([5; 32]);
        rooms.apply(&s, Event::Room(room(1)));
        let send = |rooms: &mut RoomStates, list: Vec<SessionInfo>| {
            rooms.apply(
                &s,
                Event::Sessions {
                    room: id,
                    member,
                    sessions: list,
                },
            )
        };
        send(&mut rooms, vec![session("a")]);
        send(&mut rooms, vec![session("b"), session("c")]);
        let sessions = &rooms.state(id).unwrap().sessions;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].1.len(), 2);
        send(&mut rooms, Vec::new());
        assert!(rooms.state(id).unwrap().sessions.is_empty());
    }

    #[test]
    fn room_and_debug_events_ask_for_a_debug_sync() {
        let s = server(1);
        let mut rooms = RoomStates::default();
        let id = RoomId([1; 32]);
        let change = rooms.apply(&s, Event::Room(room(1))).unwrap();
        assert!(change.debug);
        let change = rooms
            .apply(
                &s,
                Event::Debug {
                    room: id,
                    session: None,
                },
            )
            .unwrap();
        assert!(change.debug);
        let change = rooms
            .apply(
                &s,
                Event::Task {
                    room: id,
                    task: task(1, "a"),
                },
            )
            .unwrap();
        assert!(!change.debug);
    }
}

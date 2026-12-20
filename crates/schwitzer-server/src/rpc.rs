//! The `/rpc` endpoint: one request in, one reply out.
//!
//! Every handler that changes state publishes through [`outbox::commit`]: it runs inside one
//! store transaction and the events go out right after the commit, still under the store's
//! lock, so events reach subscribers in commit order. Room mutations share that sequence in
//! [`in_room`].

use std::time::Instant;

use rusqlite::Connection;
use schwitzer_proto::{
    ApiError, DebugId, DebugSession, Event, MAX_RPC_BYTES, Member, MemberId, PROTOCOL_VERSION,
    Part, Project, RPC_TIMEOUT, Reply, Request, Response, Revision, RoomId, RoomToken, SessionInfo,
    Stage, Task, caps, encoded_len, from_bytes, now_ms, to_bytes, valid_stream_name,
};
use tokio::time::timeout;
use weida::{ErrorCode, IncomingRequest, Replier, TransferMeta};

use crate::auth;
use crate::limit;
use crate::outbox::{self, Audience, Outbox};
use crate::store::{self, R};
use crate::{Shared, State};

/// Accepts requests until the replier closes, each in its own task.
pub async fn serve(state: State, replier: Replier) {
    while let Ok(request) = replier.accept().await {
        tokio::spawn(handle(state.clone(), request));
    }
}

async fn handle(state: State, mut request: IncomingRequest) {
    let caller = match auth::caller(&request) {
        Ok(caller) => caller,
        Err(e) => {
            respond(request, Err(e)).await;
            return;
        }
    };
    let body = timeout(RPC_TIMEOUT, request.body().read_capped(MAX_RPC_BYTES)).await;
    let reply: Reply = match body {
        Ok(Ok(body)) => match from_bytes::<Request>(&body) {
            Ok(req) => dispatch(&state, caller, req).await,
            Err(_) => Err(ApiError::Invalid("malformed request".into())),
        },
        Ok(Err(weida::Error::TooLarge { .. })) => {
            Err(ApiError::Invalid("request too large".into()))
        }
        Ok(Err(e)) => {
            tracing::debug!("request body not read: {e}");
            request.refuse(ErrorCode::Rejected).await;
            return;
        }
        Err(_) => {
            tracing::debug!("request body timed out");
            request.refuse(ErrorCode::Rejected).await;
            return;
        }
    };
    respond(request, reply).await;
}

/// Sends `reply` as the answer to `request`.
async fn respond(request: IncomingRequest, reply: Reply) {
    let bytes = to_bytes(&reply);
    let bytes = if bytes.len() > MAX_RPC_BYTES {
        to_bytes::<Reply>(&Err(ApiError::Internal))
    } else {
        bytes
    };
    let sent = timeout(RPC_TIMEOUT, async {
        let mut out = request.reply(TransferMeta::default()).await?;
        out.write_all(&bytes).await?;
        out.finish()
    })
    .await;
    match sent {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::debug!("reply failed: {e}"),
        Err(_) => tracing::debug!("reply timed out"),
    }
}

/// A text field: trimmed, at most `cap` bytes, and non-empty if `required`.
fn text(field: &str, value: &str, cap: usize, required: bool) -> Result<String, ApiError> {
    let value = value.trim();
    if required && value.is_empty() {
        return Err(ApiError::Invalid(format!("{field} is empty")));
    }
    if value.len() > cap {
        return Err(ApiError::Invalid(format!(
            "{field} is too long (at most {cap} bytes)"
        )));
    }
    Ok(value.to_owned())
}

/// The title (required) and the body of a task, each checked by [`text`].
fn headline(title: &str, body: &str) -> Result<(String, String), ApiError> {
    Ok((
        text("title", title, caps::TITLE, true)?,
        text("body", body, caps::BODY, false)?,
    ))
}

/// Task numbers to wait for: ascending, without duplicates, at most `caps::WAITS_FOR`.
fn waits(mut list: Vec<u64>) -> Result<Vec<u64>, ApiError> {
    list.sort_unstable();
    list.dedup();
    if list.len() > caps::WAITS_FOR {
        return Err(ApiError::Invalid(format!(
            "a task waits for at most {} tasks",
            caps::WAITS_FOR
        )));
    }
    Ok(list)
}

/// Rooms one member may belong to.
const MAX_ROOMS_PER_MEMBER: u64 = 50;

fn too_many_rooms() -> ApiError {
    ApiError::Invalid(format!(
        "you are in {MAX_ROOMS_PER_MEMBER} rooms already; leave one to create or join another"
    ))
}

/// Whether `req` spends from the caller's request budget: everything except `Hello` and
/// `JoinRoom`, which every reconnect sends (one `JoinRoom` per room), and `DebugLog`, which
/// spends from the log budget instead.
fn limited(req: &Request) -> bool {
    !matches!(
        req,
        Request::Hello { .. } | Request::JoinRoom { .. } | Request::DebugLog { .. }
    )
}

async fn dispatch(state: &State, caller: MemberId, req: Request) -> Reply {
    if limited(&req) {
        state.limits.take(caller, Instant::now()).map_err(|wait| {
            ApiError::Invalid(format!(
                "too many requests, try again in {} s",
                limit::wait_secs(wait)
            ))
        })?;
    }
    match req {
        Request::Hello { protocol, name } => {
            if protocol != PROTOCOL_VERSION {
                return Err(ApiError::Protocol);
            }
            let name = text("name", &name, caps::MEMBER_NAME, true)?;
            set_name(state, caller, name, false).await?;
            Ok(Response::Hello { member: caller })
        }
        Request::SetName { name } => {
            let name = text("name", &name, caps::MEMBER_NAME, true)?;
            set_name(state, caller, name, true).await?;
            Ok(Response::Ok)
        }
        Request::CreateRoom { name } => {
            let name = text("room name", &name, caps::ROOM_NAME, true)?;
            create_room(state, caller, name).await
        }
        Request::JoinRoom { token } => join_room(state, caller, token).await,
        Request::LeaveRoom { room } => leave_room(state, caller, room).await,
        Request::Propose {
            room,
            project,
            title,
            body,
            waits_for,
        } => {
            let (title, body) = headline(&title, &body)?;
            let waits_for = waits(waits_for)?;
            mutate(state, caller, room, move |conn, now| {
                let task = store::create_task(
                    conn,
                    &room,
                    &caller,
                    project,
                    Stage::Proposed,
                    &title,
                    &body,
                    now,
                )?;
                if waits_for.is_empty() {
                    return Ok(task);
                }
                store::set_waits(conn, &room, task.number, &waits_for, now)
            })
            .await
        }
        Request::AddIdea {
            room,
            project,
            title,
            body,
        } => {
            let (title, body) = headline(&title, &body)?;
            mutate(state, caller, room, move |conn, now| {
                store::create_task(
                    conn,
                    &room,
                    &caller,
                    project,
                    Stage::Idea,
                    &title,
                    &body,
                    now,
                )
            })
            .await
        }
        Request::ProposeIdea {
            room,
            task,
            title,
            body,
            waits_for,
        } => {
            let (title, body) = headline(&title, &body)?;
            let waits_for = waits(waits_for)?;
            mutate(state, caller, room, move |conn, now| {
                store::propose_idea(conn, &room, &caller, task, &title, &body, &waits_for, now)
            })
            .await
        }
        Request::EditTask {
            room,
            task,
            title,
            body,
            plan,
        } => {
            let (title, body) = headline(&title, &body)?;
            let plan = text("plan", &plan, caps::PLAN, false)?;
            mutate(state, caller, room, move |conn, now| {
                store::edit_task(conn, &room, &caller, task, &title, &body, &plan, now)
            })
            .await
        }
        Request::SetPriority {
            room,
            task,
            priority,
        } => {
            mutate(state, caller, room, move |conn, now| {
                store::set_priority(conn, &room, task, priority, now)
            })
            .await
        }
        Request::Decide {
            room,
            task,
            decision,
        } => {
            mutate(state, caller, room, move |conn, now| {
                store::decide(conn, &room, task, decision, now)
            })
            .await
        }
        Request::Claim {
            room,
            work,
            project,
            task,
            agent,
        } => {
            let agent = text("agent", &agent, caps::AGENT_LABEL, false)?;
            mutate_claim(state, caller, room, move |conn, now| {
                store::claim(conn, &room, &caller, work, project, task, &agent, now)
            })
            .await
        }
        Request::SubmitPlan { room, task, plan } => {
            let plan = text("plan", &plan, caps::PLAN, false)?;
            mutate(state, caller, room, move |conn, now| {
                store::submit_plan(conn, &room, &caller, task, &plan, now)
            })
            .await
        }
        Request::Finish { room, task, note } => {
            let note = text("note", &note, caps::NOTE, false)?;
            mutate(state, caller, room, move |conn, now| {
                store::finish(conn, &room, &caller, task, &note, now)
            })
            .await
        }
        Request::Unclaim { room, task, note } => {
            let note = text("note", &note, caps::NOTE, false)?;
            mutate(state, caller, room, move |conn, now| {
                store::unclaim(conn, &room, &caller, task, &note, now)
            })
            .await
        }
        Request::AddNote {
            room,
            task,
            text: note,
            agent,
        } => {
            let note = text("text", &note, caps::NOTE, true)?;
            let agent = agent_label(agent)?;
            mutate(state, caller, room, move |conn, now| {
                store::add_note(conn, &room, &caller, task, &note, agent.as_deref(), now)
            })
            .await
        }
        Request::PublishSessions { room, sessions } => {
            publish_sessions(state, caller, room, sessions).await
        }
        Request::CreateProject { room, name } => {
            let name = text("project name", &name, caps::PROJECT_NAME, true)?;
            mutate_project(state, caller, room, move |conn, now| {
                store::create_project(conn, &room, &name, now)
            })
            .await
        }
        Request::RenameProject {
            room,
            project,
            name,
        } => {
            let name = text("project name", &name, caps::PROJECT_NAME, true)?;
            mutate_project(state, caller, room, move |conn, _| {
                store::rename_project(conn, &room, project, &name)
            })
            .await
        }
        Request::MoveTask {
            room,
            task,
            project,
        } => {
            mutate(state, caller, room, move |conn, now| {
                store::move_task(conn, &room, task, project, now)
            })
            .await
        }
        Request::DeleteProject { room, project } => {
            delete_project(state, caller, room, project).await
        }
        Request::SetWaits {
            room,
            task,
            waits_for,
        } => {
            let waits_for = waits(waits_for)?;
            mutate(state, caller, room, move |conn, now| {
                store::set_waits(conn, &room, task, &waits_for, now)
            })
            .await
        }
        Request::DebugStart { room } => debug_start(state, caller, room).await,
        Request::DebugJoin { room, session } => debug_join(state, caller, room, session).await,
        Request::DebugLeave { room, session } => debug_leave(state, caller, room, session).await,
        Request::DebugLog {
            room,
            session,
            stream,
            offset,
            data,
        } => debug_log(state, caller, room, session, stream, offset, data),
        Request::DebugInstruct {
            room,
            session,
            to,
            text: instruction,
        } => {
            let instruction = text("instruction", &instruction, caps::INSTRUCTION, true)?;
            debug_instruct(state, caller, room, session, to, instruction).await
        }
        Request::SuggestRevision {
            room,
            task,
            part,
            version,
            title,
            text: new_text,
            note,
            agent,
        } => {
            let (title, body) = match part {
                Part::Details => (
                    text("title", &title, caps::TITLE, true)?,
                    text("text", &new_text, caps::BODY, false)?,
                ),
                Part::Plan => (String::new(), text("plan", &new_text, caps::PLAN, false)?),
            };
            let note = text("note", &note, caps::SUGGESTION_NOTE, false)?;
            let agent = agent_label(agent)?;
            mutate(state, caller, room, move |conn, now| {
                store::suggest(
                    conn,
                    &room,
                    &caller,
                    task,
                    part,
                    version,
                    agent.as_deref(),
                    &title,
                    &body,
                    &note,
                    now,
                )
            })
            .await
        }
        Request::ApplySuggestion {
            room,
            task,
            suggestion,
        } => {
            mutate(state, caller, room, move |conn, now| {
                store::apply_suggestion(conn, &room, task, suggestion, now)
            })
            .await
        }
        Request::DiscardSuggestion {
            room,
            task,
            suggestion,
        } => {
            mutate(state, caller, room, move |conn, now| {
                store::discard_suggestion(conn, &room, task, suggestion, now)
            })
            .await
        }
        Request::History { room, task, part } => {
            let versions = state
                .store
                .run(move |conn| {
                    store::require_member(conn, &room, &caller)?;
                    store::history(conn, &room, task, part)
                })
                .await?;
            Ok(Response::History(fit_history(versions)))
        }
        Request::GetSuggestion {
            room,
            task,
            suggestion,
        } => {
            let (suggestion, title, text) = state
                .store
                .run(move |conn| {
                    store::require_member(conn, &room, &caller)?;
                    store::suggestion(conn, &room, task, suggestion)
                })
                .await?;
            Ok(Response::Suggestion {
                suggestion,
                title,
                text,
            })
        }
        Request::Annotate {
            room,
            task,
            part,
            version,
            quote,
            text: comment,
        } => {
            let quote = text("quote", &quote, caps::ANNOTATION_QUOTE, true)?;
            let comment = text("text", &comment, caps::NOTE, true)?;
            mutate(state, caller, room, move |conn, now| {
                store::annotate(
                    conn, &room, &caller, task, part, version, &quote, &comment, now,
                )
            })
            .await
        }
        Request::ResolveAnnotation {
            room,
            task,
            annotation,
            resolved,
        } => {
            mutate(state, caller, room, move |conn, now| {
                store::resolve_annotation(conn, &room, task, annotation, resolved, now)
            })
            .await
        }
        Request::Vote { room, task, up } => {
            mutate(state, caller, room, move |conn, now| {
                store::vote(conn, &room, &caller, task, up, now)
            })
            .await
        }
    }
}

/// An optional agent label: trimmed, capped, and `None` when empty.
fn agent_label(agent: Option<String>) -> Result<Option<String>, ApiError> {
    Ok(match agent {
        Some(label) => {
            Some(text("agent", &label, caps::AGENT_LABEL, false)?).filter(|l| !l.is_empty())
        }
        None => None,
    })
}

/// Reply budget of a history: the versions, newest first, that fit one reply.
const HISTORY_BYTES: usize = MAX_RPC_BYTES - 64;

/// The longest prefix of `versions` that fits [`HISTORY_BYTES`], and always the first.
fn fit_history(mut versions: Vec<Revision>) -> Vec<Revision> {
    let mut used = 0;
    let keep = versions
        .iter()
        .position(|v| {
            used += encoded_len(v);
            used > HISTORY_BYTES
        })
        .unwrap_or(versions.len())
        .max(1);
    versions.truncate(keep);
    versions
}

/// Runs `change` in one store transaction as a member of `room`, through [`outbox::commit`]:
/// the events `change` pushes are published right after the commit. A refusal from it rolls
/// the transaction back and publishes nothing.
async fn in_room<T, C>(
    state: &State,
    caller: MemberId,
    room: RoomId,
    change: C,
) -> Result<T, ApiError>
where
    T: Send + 'static,
    C: FnOnce(&Shared, &Connection, u64, &mut Outbox) -> R<T> + Send + 'static,
{
    outbox::commit(state, move |st, conn, out| {
        store::require_member(conn, &room, &caller)?;
        change(st, conn, now_ms(), out)
    })
    .await
}

/// Refuses a `task` above its size cap, or a `room` that `task` makes too big.
fn require_fits(st: &Shared, conn: &Connection, room: &RoomId, task: &Task) -> R<()> {
    crate::require_task_fits(task)?;
    st.require_room_fits(conn, room)
}

/// Runs a task mutation as a member of `room`, publishes the resulting task to
/// the room's members and replies with it.
async fn mutate<F>(state: &State, caller: MemberId, room: RoomId, f: F) -> Reply
where
    F: FnOnce(&Connection, u64) -> R<Task> + Send + 'static,
{
    let task = in_room(state, caller, room, move |st, conn, now, out| {
        let task = f(conn, now)?;
        require_fits(st, conn, &room, &task)?;
        out.push(
            Audience::Room(room),
            Event::Task {
                room,
                task: task.clone(),
            },
        );
        Ok(task)
    })
    .await?;
    Ok(Response::Task(task))
}

/// Claims a task as a member of `room`. A claim that finds no free task changes
/// nothing and publishes nothing; otherwise the task goes to the room's members.
async fn mutate_claim<F>(state: &State, caller: MemberId, room: RoomId, f: F) -> Reply
where
    F: FnOnce(&Connection, u64) -> R<Option<Task>> + Send + 'static,
{
    let claimed = in_room(state, caller, room, move |st, conn, now, out| {
        let task = f(conn, now)?;
        if let Some(task) = &task {
            require_fits(st, conn, &room, task)?;
            out.push(
                Audience::Room(room),
                Event::Task {
                    room,
                    task: task.clone(),
                },
            );
        }
        Ok(task)
    })
    .await?;
    Ok(Response::Claimed(claimed))
}

/// Runs a project mutation as a member of `room`, publishes the resulting
/// project to the room's members and replies with it.
async fn mutate_project<F>(state: &State, caller: MemberId, room: RoomId, f: F) -> Reply
where
    F: FnOnce(&Connection, u64) -> R<Project> + Send + 'static,
{
    let project = in_room(state, caller, room, move |st, conn, now, out| {
        let project = f(conn, now)?;
        st.require_room_fits(conn, &room)?;
        out.push(
            Audience::Room(room),
            Event::Project {
                room,
                project: project.clone(),
            },
        );
        Ok(project)
    })
    .await?;
    Ok(Response::Project(project))
}

/// Deletes an empty project as a member of `room`, then tells the room's members.
async fn delete_project(state: &State, caller: MemberId, room: RoomId, project: u64) -> Reply {
    in_room(state, caller, room, move |_, conn, _, out| {
        store::delete_project(conn, &room, project)?;
        out.push(
            Audience::Room(room),
            Event::ProjectDeleted { room, project },
        );
        Ok(())
    })
    .await?;
    Ok(Response::Ok)
}

/// Stores the caller's name and tells their rooms; `always` also when it did
/// not change.
async fn set_name(
    state: &State,
    caller: MemberId,
    name: String,
    always: bool,
) -> Result<(), ApiError> {
    outbox::commit(state, move |st, conn, out| {
        let changed = store::upsert_person(conn, &caller, &name)?;
        if changed || always {
            st.announce(conn, &caller, out)?;
        }
        Ok(())
    })
    .await
}

async fn create_room(state: &State, caller: MemberId, name: String) -> Reply {
    let token = RoomToken::random();
    let id = RoomId::of(&token);
    outbox::commit(state, move |st, tx, out| {
        if store::membership_count(tx, &caller)? >= MAX_ROOMS_PER_MEMBER {
            return Err(too_many_rooms().into());
        }
        store::create_room(tx, &id, &name, &caller, now_ms())?;
        let room = st.room_state(tx, &id)?;
        out.push(Audience::Members(vec![caller]), Event::Room(room));
        Ok(())
    })
    .await?;
    Ok(Response::Room { id, token })
}

async fn join_room(state: &State, caller: MemberId, token: RoomToken) -> Reply {
    let id = RoomId::of(&token);
    outbox::commit(state, move |st, tx, out| {
        if !store::room_exists(tx, &id)? {
            return Err(ApiError::NoSuchRoom.into());
        }
        let added = store::add_member(tx, &id, &caller, now_ms())?;
        if !added {
            return Ok(());
        }
        if store::membership_count(tx, &caller)? > MAX_ROOMS_PER_MEMBER {
            return Err(too_many_rooms().into());
        }
        let snapshot = Event::Room(st.room_state(tx, &id)?);
        crate::require_room_fits(&snapshot)?;
        let others: Vec<MemberId> = store::room_member_ids(tx, &id)?
            .into_iter()
            .filter(|m| *m != caller)
            .collect();
        let member = Member {
            id: caller,
            name: store::person_name(tx, &caller)?,
            online: st.hub.is_online(&caller),
        };
        out.push(Audience::Members(vec![caller]), snapshot);
        out.push(
            Audience::Members(others),
            Event::Member { room: id, member },
        );
        Ok(())
    })
    .await?;
    Ok(Response::Room { id, token })
}

async fn leave_room(state: &State, caller: MemberId, room: RoomId) -> Reply {
    in_room(state, caller, room, move |st, conn, _, out| {
        store::remove_member(conn, &room, &caller)?;
        st.sessions.clear(&room, &caller);
        let member = Member {
            id: caller,
            name: store::person_name(conn, &caller)?,
            online: false,
        };
        let debug = st.debug.remove_member(&room, &caller);
        out.push(Audience::Members(vec![caller]), Event::Left { room });
        // `Room` resolves after `remove_member`: the leaver is not among the others.
        out.push(Audience::Room(room), Event::Member { room, member });
        out.push(
            Audience::Room(room),
            Event::Sessions {
                room,
                member: caller,
                sessions: Vec::new(),
            },
        );
        if let Some(session) = debug {
            out.push(Audience::Room(room), Event::Debug { room, session });
        }
        Ok(())
    })
    .await?;
    Ok(Response::Ok)
}

async fn publish_sessions(
    state: &State,
    caller: MemberId,
    room: RoomId,
    sessions: Vec<SessionInfo>,
) -> Reply {
    if sessions.len() > caps::SESSIONS_PER_PUBLISH {
        return Err(ApiError::Invalid(format!(
            "sessions has more than {} entries",
            caps::SESSIONS_PER_PUBLISH
        )));
    }
    if sessions
        .iter()
        .any(|s| s.projects.len() > caps::SESSION_PROJECTS)
    {
        return Err(ApiError::Invalid(format!(
            "a session names more than {} projects",
            caps::SESSION_PROJECTS
        )));
    }
    let sessions: Vec<SessionInfo> = sessions
        .into_iter()
        .map(|s| SessionInfo {
            id: caps::clamp(&s.id, caps::SESSION_TITLE).to_owned(),
            title: caps::clamp(&s.title, caps::SESSION_TITLE).to_owned(),
            project: caps::clamp(&s.project, caps::SESSION_TITLE).to_owned(),
            model: caps::clamp(&s.model, caps::SESSION_TITLE).to_owned(),
            ..s
        })
        .collect();
    outbox::commit(state, move |st, conn, out| {
        store::require_member(conn, &room, &caller)?;
        if !sessions.is_empty() {
            let mut snapshot = st.room_state(conn, &room)?;
            snapshot.sessions.retain(|(m, _)| *m != caller);
            snapshot.sessions.push((caller, sessions.clone()));
            crate::require_room_fits(&Event::Room(snapshot))?;
        }
        st.sessions.set(room, caller, sessions.clone());
        out.push(
            Audience::Room(room),
            Event::Sessions {
                room,
                member: caller,
                sessions,
            },
        );
        Ok(())
    })
    .await?;
    Ok(Response::Ok)
}

/// Runs `change` as a member of `room`, then publishes the event it returns to its
/// audience. The debug sessions live in memory; the store only checks membership and lists
/// the members, and its lock keeps the events in order.
async fn in_debug<T, C>(
    state: &State,
    caller: MemberId,
    room: RoomId,
    change: C,
) -> Result<T, ApiError>
where
    T: Send + 'static,
    C: FnOnce(&Shared) -> Result<(T, Option<(Audience, Event)>), ApiError> + Send + 'static,
{
    outbox::commit(state, move |st, conn, out| {
        store::require_member(conn, &room, &caller)?;
        let (value, event) = change(st)?;
        if let Some((to, event)) = event {
            out.push(to, event);
        }
        Ok(value)
    })
    .await
}

fn debug_event(room: RoomId, session: Option<DebugSession>) -> Option<(Audience, Event)> {
    Some((Audience::Room(room), Event::Debug { room, session }))
}

async fn debug_start(state: &State, caller: MemberId, room: RoomId) -> Reply {
    let session = in_debug(state, caller, room, move |st| {
        let s = st.debug.start(room, caller, now_ms())?;
        Ok((s.clone(), debug_event(room, Some(s))))
    })
    .await?;
    Ok(Response::Debug(session))
}

async fn debug_join(state: &State, caller: MemberId, room: RoomId, session: DebugId) -> Reply {
    let session = in_debug(state, caller, room, move |st| {
        let (s, changed) = st.debug.join(&room, session, caller)?;
        let event = changed
            .then(|| debug_event(room, Some(s.clone())))
            .flatten();
        Ok((s, event))
    })
    .await?;
    Ok(Response::Debug(session))
}

async fn debug_leave(state: &State, caller: MemberId, room: RoomId, session: DebugId) -> Reply {
    in_debug(state, caller, room, move |st| {
        let after = st.debug.leave(&room, session, caller)?;
        Ok(((), debug_event(room, after)))
    })
    .await?;
    Ok(Response::Ok)
}

async fn debug_instruct(
    state: &State,
    caller: MemberId,
    room: RoomId,
    session: DebugId,
    to: Vec<MemberId>,
    text: String,
) -> Reply {
    let instruction = in_debug(state, caller, room, move |st| {
        let (instruction, publish) =
            st.debug
                .instruct(&room, session, caller, to, text, now_ms())?;
        let event = Event::DebugInstruction {
            room,
            session,
            instruction: instruction.clone(),
        };
        Ok((instruction, Some((Audience::Members(publish), event))))
    })
    .await?;
    Ok(Response::DebugInstruction(instruction))
}

/// Relays log bytes to the session's other members. Membership of the session implies
/// membership of the room (leaving the room leaves the session), so the store is not asked.
fn debug_log(
    state: &State,
    caller: MemberId,
    room: RoomId,
    session: DebugId,
    stream: String,
    offset: u64,
    data: Vec<u8>,
) -> Reply {
    if !valid_stream_name(&stream) {
        return Err(ApiError::Invalid("invalid stream name".into()));
    }
    if data.is_empty() || data.len() > caps::DEBUG_CHUNK {
        return Err(ApiError::Invalid(format!(
            "log data must hold 1 to {} bytes",
            caps::DEBUG_CHUNK
        )));
    }
    let targets = state.debug.log_targets(&room, session, &caller)?;
    state
        .log_budget
        .take(caller, data.len(), Instant::now())
        .map_err(|wait| ApiError::LogBudget(limit::wait_secs(wait)))?;
    state.hub.publish(
        &targets,
        &Event::DebugLog {
            room,
            session,
            from: caller,
            stream,
            offset,
            data,
        },
    );
    Ok(Response::Ok)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use schwitzer_proto::{Decision, MAX_EVENT_FRAME, read_frame};

    use super::*;
    use crate::hub::Subscription;
    use crate::store::Store;

    fn state() -> State {
        Arc::new(Shared::new(Store::in_memory()))
    }

    fn member(n: u8) -> MemberId {
        MemberId([n; 32])
    }

    /// Greets as member `n` and subscribes to their events.
    async fn join(state: &State, n: u8) -> (MemberId, Subscription) {
        let id = member(n);
        let sub = state.hub.subscribe(id);
        let hello = Request::Hello {
            protocol: PROTOCOL_VERSION,
            name: format!("member {n}"),
        };
        dispatch(state, id, hello).await.unwrap();
        (id, sub)
    }

    /// The next event in `sub`'s queue; it must be there already: publishing happens before
    /// `dispatch` returns.
    async fn next(sub: &mut Subscription) -> Event {
        let frame = sub.rx.try_recv().expect("an event is queued");
        read_frame::<Event, _>(&mut &frame[..], MAX_EVENT_FRAME)
            .await
            .unwrap()
            .unwrap()
    }

    fn none(sub: &mut Subscription) {
        assert!(sub.rx.try_recv().is_err(), "no event expected");
    }

    fn drain(sub: &mut Subscription) {
        while sub.rx.try_recv().is_ok() {}
    }

    #[tokio::test]
    async fn a_change_reaches_every_member_once_committed_and_a_refusal_reaches_nobody() {
        let state = state();
        let (a, mut sa) = join(&state, 1).await;
        let (b, mut sb) = join(&state, 2).await;
        drain(&mut sa);
        drain(&mut sb);

        let created = dispatch(
            &state,
            a,
            Request::CreateRoom {
                name: "crew".into(),
            },
        )
        .await
        .unwrap();
        let Response::Room { id: room, token } = created else {
            panic!("expected a room");
        };
        assert!(matches!(next(&mut sa).await, Event::Room(_)));
        none(&mut sb);

        dispatch(&state, b, Request::JoinRoom { token })
            .await
            .unwrap();
        assert!(matches!(next(&mut sb).await, Event::Room(_)));
        assert!(matches!(next(&mut sa).await, Event::Member { .. }));
        none(&mut sa);

        let project = dispatch(
            &state,
            a,
            Request::CreateProject {
                room,
                name: "app".into(),
            },
        )
        .await
        .unwrap();
        let Response::Project(project) = project else {
            panic!("expected a project");
        };
        assert!(matches!(next(&mut sa).await, Event::Project { .. }));
        assert!(matches!(next(&mut sb).await, Event::Project { .. }));

        dispatch(
            &state,
            b,
            Request::Propose {
                room,
                project: project.id,
                title: "t".into(),
                body: String::new(),
                waits_for: Vec::new(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(next(&mut sa).await, Event::Task { .. }));
        assert!(matches!(next(&mut sb).await, Event::Task { .. }));

        let decide = |decision| Request::Decide {
            room,
            task: 1,
            decision,
        };
        dispatch(&state, a, decide(Decision::Accept)).await.unwrap();
        for sub in [&mut sa, &mut sb] {
            let Event::Task { task, .. } = next(sub).await else {
                panic!("expected a task");
            };
            assert_eq!(task.stage, Stage::Accepted);
        }

        let refused = dispatch(&state, a, decide(Decision::Approve)).await;
        assert!(matches!(
            refused,
            Err(ApiError::WrongStage(Stage::Accepted))
        ));
        none(&mut sa);
        none(&mut sb);
    }

    #[tokio::test]
    async fn leaving_tells_the_leaver_and_then_the_others() {
        let state = state();
        let (a, mut sa) = join(&state, 1).await;
        let (b, mut sb) = join(&state, 2).await;
        let Response::Room { id: room, token } = dispatch(
            &state,
            a,
            Request::CreateRoom {
                name: "crew".into(),
            },
        )
        .await
        .unwrap() else {
            panic!("expected a room");
        };
        dispatch(&state, b, Request::JoinRoom { token })
            .await
            .unwrap();
        drain(&mut sa);
        drain(&mut sb);

        dispatch(&state, b, Request::LeaveRoom { room })
            .await
            .unwrap();
        assert!(matches!(next(&mut sb).await, Event::Left { room: r } if r == room));
        none(&mut sb);
        assert!(matches!(next(&mut sa).await, Event::Member { .. }));
        let Event::Sessions {
            member, sessions, ..
        } = next(&mut sa).await
        else {
            panic!("expected sessions");
        };
        assert_eq!(member, b);
        assert!(sessions.is_empty());
        none(&mut sa);
    }

    #[tokio::test]
    async fn joining_again_publishes_nothing() {
        let state = state();
        let (a, mut sa) = join(&state, 1).await;
        let Response::Room { token, .. } = dispatch(
            &state,
            a,
            Request::CreateRoom {
                name: "crew".into(),
            },
        )
        .await
        .unwrap() else {
            panic!("expected a room");
        };
        drain(&mut sa);
        dispatch(&state, a, Request::JoinRoom { token })
            .await
            .unwrap();
        none(&mut sa);
    }
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State {
    pub phase: Phase,
    pub priority: u8,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Phase {
    Idle,
    Assigned,
    Executing,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event {
    Assign,
    Start,
    Pause,
    Resume,
    Complete,
    Fail,
    Cancel,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error {
    AlreadyActive,
    TerminalTask,
    InvalidTransition,
}

/// @lean_bridge transition
pub fn step(s: State, event: Event) -> Result<State, Error> {
    let phase = match (s.phase, event) {
        (Phase::Completed | Phase::Failed | Phase::Cancelled, _) => {
            return Err(Error::TerminalTask);
        }
        (Phase::Assigned | Phase::Executing | Phase::Paused, Event::Assign) => {
            return Err(Error::AlreadyActive);
        }
        (Phase::Idle, Event::Assign) => Phase::Assigned,
        (Phase::Assigned, Event::Start) | (Phase::Paused, Event::Resume) => Phase::Executing,
        (Phase::Executing, Event::Pause) => Phase::Paused,
        (Phase::Executing, Event::Complete) => Phase::Completed,
        (Phase::Executing | Phase::Paused, Event::Fail) => Phase::Failed,
        (Phase::Assigned | Phase::Executing | Phase::Paused, Event::Cancel) => Phase::Cancelled,
        _ => return Err(Error::InvalidTransition),
    };
    Ok(State {
        phase,
        priority: s.priority,
    })
}

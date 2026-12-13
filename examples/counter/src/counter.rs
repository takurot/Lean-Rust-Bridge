/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State {
    pub count: u8,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event {
    Inc,
    Dec,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error {
    Full,
    Empty,
}

/// Bounded counter transition (`0..=3`) following the SPEC §4.2 pre-checked arithmetic contract.
///
/// @lean_bridge transition
pub fn step(s: State, e: Event) -> Result<State, Error> {
    match e {
        Event::Inc => {
            if s.count < 3 {
                match s.count.checked_add(1) {
                    Some(next) => Ok(State { count: next }),
                    None => Err(Error::Full),
                }
            } else {
                Err(Error::Full)
            }
        }
        Event::Dec => {
            if s.count > 0 {
                match s.count.checked_sub(1) {
                    Some(prev) => Ok(State { count: prev }),
                    None => Err(Error::Empty),
                }
            } else {
                Err(Error::Empty)
            }
        }
    }
}

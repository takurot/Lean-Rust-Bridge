//! Phase 0 Bounded Counter (`0..3`) Rust target implementation.
//!
//! Note: `State`, `Event`, and `Error` intentionally derive only `Clone` and `Debug`
//! (not `PartialEq`) to validate `docs/SPEC.md` §4.1 / §7.1 structural comparison.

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

/// @lean_bridge transition
pub fn step(s: State, e: Event) -> Result<State, Error> {
    match e {
        Event::Inc if s.count < 3 => Ok(State { count: s.count + 1 }),
        Event::Dec if s.count > 0 => Ok(State { count: s.count - 1 }),
        Event::Inc => Err(Error::Full),
        Event::Dec => Err(Error::Empty),
    }
}

/// Faulty variant #1 (`SPEC.md` §3): always returns `Err(Error::Full)` (7/8 mismatches).
pub fn step_always_full(_s: State, _e: Event) -> Result<State, Error> {
    Err(Error::Full)
}

/// Faulty variant #2 (`SPEC.md` §3): returns input state unchanged on success branches (6/8 mismatches).
pub fn step_identity_ok(s: State, e: Event) -> Result<State, Error> {
    match e {
        Event::Inc if s.count < 3 => Ok(s),
        Event::Dec if s.count > 0 => Ok(s),
        Event::Inc => Err(Error::Full),
        Event::Dec => Err(Error::Empty),
    }
}

/// Faulty variant #3 (`SPEC.md` §3): swaps `Empty` to `Full` (1/8 mismatches).
pub fn step_swapped_empty(s: State, e: Event) -> Result<State, Error> {
    match e {
        Event::Inc if s.count < 3 => Ok(State { count: s.count + 1 }),
        Event::Dec if s.count > 0 => Ok(State { count: s.count - 1 }),
        Event::Inc | Event::Dec => Err(Error::Full),
    }
}

/// Faulty variant #4 (`SPEC.md` §3): wraps modulo 4 at both boundaries (2/8 mismatches).
pub fn step_wrap_mod4(s: State, e: Event) -> Result<State, Error> {
    match e {
        Event::Inc => Ok(State {
            count: (s.count + 1) % 4,
        }),
        Event::Dec => Ok(State {
            count: (s.count + 3) % 4,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_variants_compile_and_execute() {
        assert!(matches!(
            step(State { count: 0 }, Event::Inc),
            Ok(State { count: 1 })
        ));
        assert!(matches!(
            step(State { count: 3 }, Event::Inc),
            Err(Error::Full)
        ));
        assert!(matches!(
            step(State { count: 0 }, Event::Dec),
            Err(Error::Empty)
        ));
        assert!(matches!(
            step_always_full(State { count: 0 }, Event::Inc),
            Err(Error::Full)
        ));
        assert!(matches!(
            step_identity_ok(State { count: 1 }, Event::Dec),
            Ok(State { count: 1 })
        ));
        assert!(matches!(
            step_identity_ok(State { count: 3 }, Event::Inc),
            Err(Error::Full)
        ));
        assert!(matches!(
            step_identity_ok(State { count: 0 }, Event::Dec),
            Err(Error::Empty)
        ));
        assert!(matches!(
            step_swapped_empty(State { count: 0 }, Event::Dec),
            Err(Error::Full)
        ));
        assert!(matches!(
            step_wrap_mod4(State { count: 3 }, Event::Inc),
            Ok(State { count: 0 })
        ));
        assert!(matches!(
            step_wrap_mod4(State { count: 0 }, Event::Dec),
            Ok(State { count: 3 })
        ));
    }
}

use ratatui_core::buffer::Buffer;
use ratatui_core::layout::Rect;
use ratatui_core::widgets::StatefulWidget;
use ratatui_widgets::list::{List, ListState};

/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State {
    pub items: u8,
    /// Zero is unselected. Positive values are one-based indices.
    pub selection: u8,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event {
    Next,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error {
    SelectionOverflow,
}

/// @lean_bridge transition
pub fn step(s: State, e: Event) -> Result<State, Error> {
    let selected = s.selection.checked_sub(1).map(usize::from);
    let mut list_state = ListState::default().with_selected(selected);
    let area = Rect::new(0, 0, 8, 4);
    let list = List::new(vec!["item"; usize::from(s.items)]);
    StatefulWidget::render(list, area, &mut Buffer::empty(area), &mut list_state);
    match e {
        Event::Next => list_state.select_next(),
    }
    let selection = match list_state.selected() {
        Some(index) => u8::try_from(index)
            .ok()
            .and_then(|index| index.checked_add(1))
            .ok_or(Error::SelectionOverflow)?,
        None => 0,
    };
    Ok(State {
        items: s.items,
        selection,
    })
}

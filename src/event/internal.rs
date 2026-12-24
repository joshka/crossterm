use crate::event::Event;

/// What an event source returns.
#[derive(Debug, PartialOrd, PartialEq, Hash, Clone, Eq)]
pub(crate) enum InternalEvent {
    /// An event. [`Event::Unknown`] may be the reply to a query.
    Event(Event),
}

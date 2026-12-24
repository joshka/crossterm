use crate::event::Event;

/// What an event source returns.
#[derive(Debug, PartialOrd, PartialEq, Hash, Clone, Eq)]
// Never constructed on targets without an event source.
#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
pub(crate) enum InternalEvent {
    /// An event. [`Event::Unknown`] may be the reply to a query.
    Event(Event),
}

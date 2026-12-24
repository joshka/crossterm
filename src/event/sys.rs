#[cfg(all(unix, feature = "event-stream"))]
pub(crate) use unix::waker::Waker;
#[cfg(all(windows, feature = "event-stream"))]
pub(crate) use windows::waker::Waker;

#[cfg(all(unix, feature = "events"))]
pub(crate) mod frame;
#[cfg(all(unix, feature = "events"))]
pub(crate) mod parse;
#[cfg(all(unix, feature = "events"))]
pub(crate) mod parser;
#[cfg(unix)]
pub(crate) mod unix;
#[cfg(windows)]
pub(crate) mod windows;

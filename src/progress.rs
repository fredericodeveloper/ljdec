//! Cross-platform progress reporting.
//!
//! The C++ original uses Win32 console APIs (`WriteConsoleA`) to draw a
//! progress bar on the current line. The library only defines the trait;
//! concrete reporters (e.g. the console bar in the `ljdec` executable) live
//! outside this crate so it stays free of platform I/O.

/// A progress reporter. Implementors are called by the bytecode reader, the
/// AST builder, and the Lua writer to update the progress bar.
pub trait Progress {
    /// Called once at the start of a unit of work.
    fn start(&mut self);
    /// Update the bar. `done` and `total` are in the same units.
    fn update(&mut self, done: f64, total: f64);
    /// Called once at the end of a unit of work.
    fn end(&mut self);
}

/// A no-op reporter (used when progress is not wanted, e.g. tests).
pub struct NullProgress;

impl Progress for NullProgress {
    fn start(&mut self) {}
    fn update(&mut self, _done: f64, _total: f64) {}
    fn end(&mut self) {}
}

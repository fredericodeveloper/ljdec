//! Error handling.
//!
//! Mirrors the C++ `Error` struct + `assert` function. Assertions that fail
//! while decompiling a file produce an `Error` that is either reported to the
//! user (and, in interactive mode, prompts a dialog) or, with
//! `--silent_assertions`, causes the file to be skipped.

/// A decompilation error, carrying enough context to report to the user.
#[derive(Debug, Clone)]
pub struct Error {
    pub message: String,
    pub file_path: String,
    pub function: String,
    pub source: String,
    pub line: u32,
}

impl Error {
    pub fn new(
        message: impl Into<String>,
        file_path: impl Into<String>,
        (function, source, line): (&str, &str, u32),
    ) -> Self {
        Self {
            message: message.into(),
            file_path: file_path.into(),
            function: function.into(),
            source: source.into(),
            line,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Error running {}\nSource: {}:{}\n\n{}",
            self.function, self.source, self.line, self.message
        )
    }
}

impl std::error::Error for Error {}

/// The C++ `assert` function: throw an [`Error`] if the condition is false.
///
/// The `DEBUG_INFO!` macro expands to a `(function, file, line)` tuple.
#[macro_export]
macro_rules! assert {
    ($cond:expr, $msg:expr, $path:expr, $info:expr) => {
        if !($cond) {
            return Err($crate::error::Error::new($msg, $path, $info));
        }
    };
}

/// Free-function form of `assert` for use inside closures / non-macro contexts.
pub fn assert(
    cond: bool,
    message: impl Into<String>,
    file_path: impl Into<String>,
    (function, source, line): (&str, &str, u32),
) -> Result<(), Error> {
    if !cond {
        Err(Error::new(message, file_path, (function, source, line)))
    } else {
        Ok(())
    }
}

//! LuaJIT decompiler (Rust port of `luajit-decompiler-v2`).
//!
//! Thin executable front-end: parses CLI arguments, reads bytecode files,
//! drives the library pipeline, and writes the output. All decompilation
//! logic lives in the crate's library target (`src/lib.rs`), which performs
//! no filesystem access, so it can also be compiled to WebAssembly.
//!
//! Cross-platform: the Windows-specific parts of the C++ original
//! (console APIs, message boxes, file dialogs) are replaced with plain
//! `stdout`/`stdin` interaction.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use ljdec::ast;
use ljdec::bytecode;
use ljdec::error::Error;
use ljdec::lua;
use ljdec::progress::Progress;
use ljdec::util;

/// A console reporter that draws a `[====  ...]` style bar on the current line.
/// (The library defines the `Progress` trait; the concrete stdout reporter
/// lives here so the library stays free of platform I/O.)
struct ConsoleProgress {
    active: bool,
}

impl ConsoleProgress {
    fn new() -> Self {
        Self { active: false }
    }
}

impl Default for ConsoleProgress {
    fn default() -> Self {
        Self::new()
    }
}

impl Progress for ConsoleProgress {
    fn start(&mut self) {
        self.update(0.0, 100.0);
    }

    fn update(&mut self, done: f64, total: f64) {
        let width = 20;
        let threshold = (width as f64 / total * done).round() as usize;

        let mut bar = String::with_capacity(2 + width + 1);
        bar.push_str("[");
        for i in 0..width {
            bar.push(if i < threshold { '=' } else { ' ' });
        }
        bar.push(']');

        let out = format!("\r{}", bar);
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
        self.active = true;
    }

    fn end(&mut self) {
        if !self.active {
            return;
        }
        let out = "\r                      \r";
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
        self.active = false;
    }
}

/// CLI arguments, port of the C++ `arguments` struct.
#[derive(Default)]
struct Arguments {
    show_help: bool,
    silent_assertions: bool,
    force_overwrite: bool,
    ignore_debug_info: bool,
    minimize_diffs: bool,
    unrestricted_ascii: bool,
    input_path: String,
    output_path: String,
    extension_filter: String,
}

/// What to do after a decompilation error (port of the message-box buttons).
enum ErrorChoice {
    Retry,
    Skip,
    Abort,
}

struct RunState {
    files_skipped: u32,
}

fn print(message: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(message.as_bytes());
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
}

fn string_to_lowercase(s: &str) -> String {
    s.to_ascii_lowercase()
}

/// Port of `parse_arguments`. Returns `Err(invalid_argument)` when an
/// unrecognized argument is found (the C++ original returns the bad `argv`
/// entry).
///
/// Mirrors the original's quirk that the input path must be the first
/// argument: if `argv[1]` starts with `-`, options are scanned but any
/// positional argument afterwards is rejected.
fn parse_arguments(args: &[String]) -> Result<Arguments, String> {
    let mut arguments = Arguments::default();

    if args.is_empty() {
        return Ok(arguments);
    }

    // argv[1] is the input path unless it looks like an option.
    let mut is_input_path_set = true;
    let mut input_path = args[0].clone();
    if input_path.starts_with('-') {
        input_path.clear();
        is_input_path_set = false;
    }
    arguments.input_path = input_path;

    let mut i = if is_input_path_set { 1 } else { 0 };
    while i < args.len() {
        let argument = args[i].clone();
        // Advance past the argument itself; value-consuming arms below then
        // advance past their value as well.
        i += 1;

        if argument.len() >= 2 && argument.starts_with('-') {
            if argument.as_bytes()[1] == b'-' {
                // Long option.
                let long = &argument[2..];
                match long {
                    "extension" => {
                        if i < args.len() {
                            arguments.extension_filter = args[i].clone();
                            i += 1;
                            continue;
                        }
                    }
                    "force_overwrite" => {
                        arguments.force_overwrite = true;
                        continue;
                    }
                    "help" => {
                        arguments.show_help = true;
                        continue;
                    }
                    "ignore_debug_info" => {
                        arguments.ignore_debug_info = true;
                        continue;
                    }
                    "minimize_diffs" => {
                        arguments.minimize_diffs = true;
                        continue;
                    }
                    "output" => {
                        if i < args.len() {
                            arguments.output_path = args[i].clone();
                            i += 1;
                            continue;
                        }
                    }
                    "silent_assertions" => {
                        arguments.silent_assertions = true;
                        continue;
                    }
                    "unrestricted_ascii" => {
                        arguments.unrestricted_ascii = true;
                        continue;
                    }
                    _ => {}
                }
            } else if argument.len() == 2 {
                // Short option.
                match argument.as_bytes()[1] {
                    b'e' | b'o' => {
                        if i < args.len() {
                            if argument.as_bytes()[1] == b'e' {
                                arguments.extension_filter = args[i].clone();
                            } else {
                                arguments.output_path = args[i].clone();
                            }
                            i += 1;
                            continue;
                        }
                        // Missing value: the C++ original reports the
                        // argument as invalid.
                        return Err(argument);
                    }
                    b'f' => {
                        arguments.force_overwrite = true;
                        continue;
                    }
                    b'?' | b'h' => {
                        arguments.show_help = true;
                        continue;
                    }
                    b'i' => {
                        arguments.ignore_debug_info = true;
                        continue;
                    }
                    b'm' => {
                        arguments.minimize_diffs = true;
                        continue;
                    }
                    b's' => {
                        arguments.silent_assertions = true;
                        continue;
                    }
                    b'u' => {
                        arguments.unrestricted_ascii = true;
                        continue;
                    }
                    _ => {}
                }
            }
        }

        // Not a recognized option.
        return Err(argument);
    }

    Ok(arguments)
}

fn print_help() {
    print(
        "Usage: ljdec INPUT_PATH [options]\n\
         \n\
         Available options:\n\
         \x20 -h, -?, --help\t\tShow this message\n\
         \x20 -o, --output OUTPUT_PATH\tOverride default output directory\n\
         \x20 -e, --extension EXTENSION\tOnly decompile files with the specified extension\n\
         \x20 -s, --silent_assertions\tDisable assertion error pop-up window\n\
         \t\t\t\t  and auto skip files that fail to decompile\n\
         \x20 -f, --force_overwrite\t\tAlways overwrite existing files\n\
         \x20 -i, --ignore_debug_info\tIgnore bytecode debug info\n\
         \x20 -m, --minimize_diffs\t\tOptimize output formatting to help minimize diffs\n\
         \x20 -u, --unrestricted_ascii\tDisable default UTF-8 encoding and string restrictions",
    );
}

/// Normalizes an extension filter the way the C++ original does: prepend a
/// dot if missing and lowercase it.
fn normalize_extension_filter(filter: &str) -> String {
    let mut filter = filter.to_string();
    if !filter.is_empty() && !filter.starts_with('.') {
        filter.insert(0, '.');
    }
    string_to_lowercase(&filter)
}

/// Lowercased extension of a file name including the dot ("" when none).
fn file_extension_lower(name: &str) -> String {
    match Path::new(name).extension() {
        Some(ext) => string_to_lowercase(&format!(".{}", ext.to_string_lossy())),
        None => String::new(),
    }
}

fn output_file_name(file_name: &str) -> String {
    let path = Path::new(file_name);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| file_name.to_string());
    format!("{}.lua", stem)
}

/// The C++ original prompts to confirm overwriting an existing file; instead
/// this never clobbers an existing file — it picks a fresh name (e.g.
/// `init.lua` -> `init (1).lua`) so previous output is preserved. Pass
/// `-f` / `--force_overwrite` to overwrite as the C++ original does.
fn resolve_output_file(output_file: &Path, force_overwrite: bool) -> PathBuf {
    if force_overwrite || !output_file.exists() {
        return output_file.to_path_buf();
    }
    PathBuf::from(unique_file_path(&output_file.to_string_lossy()))
}

/// Derives a not-yet-existing path from `path` by inserting a ` (N)`
/// counter before the extension (`init.lua` -> `init (1).lua` ->
/// `init (2).lua`, ...). Used to avoid overwriting existing files.
fn unique_file_path(path: &str) -> String {
    let p = Path::new(path);
    let parent = p.parent().unwrap_or_else(|| Path::new(""));
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string_lossy().into_owned());
    let ext = p.extension().map(|e| e.to_string_lossy().into_owned());
    let mut n = 1usize;
    loop {
        let name = match &ext {
            Some(e) => format!("{} ({}).{}", stem, n, e),
            None => format!("{} ({})", stem, n),
        };
        let candidate = parent.join(name);
        if !candidate.exists() {
            return candidate.to_string_lossy().into_owned();
        }
        n += 1;
    }
}

/// Decompiles a single file through the full pipeline.
fn decompile_pipeline(
    input_file: &Path,
    output_file: &Path,
    arguments: &Arguments,
    progress: &mut dyn Progress,
) -> Result<(), Error> {
    let input_str = input_file.to_string_lossy().to_string();

    print("--------------------");
    print(&format!("Input file: {}", input_str));
    print("Reading bytecode...");
    let data = std::fs::read(input_file).map_err(|_e| {
        Error::new(
            "Unable to open file",
            &input_str,
            ("read_file", file!(), line!()),
        )
    })?;
    let bytecode = Rc::new(bytecode::parse(&data, &input_str, progress)?);

    print("Building ast...");
    let mut ast =
        ast::Ast::new(Rc::clone(&bytecode), arguments.ignore_debug_info, arguments.minimize_diffs);
    ast.build(progress)?;
    if std::env::var("LJDEC_DEBUG_SCOPES").is_ok() {
        ast.debug_missing_scopes();
        ast.debug_null_exprs();
    }

    print("Writing lua source...");
    // Pick the final output path up front (auto-rename when it already
    // exists) so the writer reports it in error messages.
    let output_path = resolve_output_file(output_file, arguments.force_overwrite);
    let mut lua = lua::Lua::new(
        Rc::clone(&bytecode),
        &ast,
        output_path.to_string_lossy().to_string(),
        arguments.minimize_diffs,
        arguments.unrestricted_ascii,
        progress,
    );
    let buffer = lua.run()?;

    std::fs::write(&output_path, &buffer).map_err(|e| {
        Error::new(
            format!("Failed writing to file: {}", e),
            output_path.to_string_lossy().to_string(),
            ("write_file", file!(), line!()),
        )
    })?;

    // Report the path actually written: resolve_output_file may have
    // redirected it to a fresh name when the requested one already existed.
    print(&format!("Output file: {}", output_path.display()));
    Ok(())
}

/// Handles one error the way the C++ original handles its message box:
/// silent mode skips, otherwise prompts Retry / Skip / Abort.
fn handle_decompile_error(
    error: &Error,
    input_file: &Path,
    arguments: &Arguments,
    state: &mut RunState,
) -> ErrorChoice {
    if arguments.silent_assertions {
        print(&format!("\n{}", error));
        state.files_skipped += 1;
        return ErrorChoice::Skip;
    }

    // The C++ dialog includes the file path; mirror that in the prompt.
    print(&format!(
        "\nError running {}\nSource: {}:{}\n\nFile: {}\n\n{}",
        error.function, error.source, error.line, input_file.display(), error.message
    ));

    loop {
        eprint!("[T]ry again, [S]kip, [A]bort (default: skip): ");
        let _ = std::io::stderr().flush();

        let mut input = String::new();
        match std::io::stdin().read_line(&mut input) {
            Ok(0) => {
                // EOF: fall back to the default (Continue/Skip).
                println!("File skipped.");
                state.files_skipped += 1;
                return ErrorChoice::Skip;
            }
            Ok(_) => {
                let choice = input.trim().to_ascii_lowercase();
                match choice.as_str() {
                    "t" | "try" | "retry" => {
                        print("Retrying...");
                        return ErrorChoice::Retry;
                    }
                    "a" | "abort" | "cancel" => {
                        return ErrorChoice::Abort;
                    }
                    _ => {
                        // Default (MB_DEFBUTTON3 = Continue).
                        print("File skipped.");
                        state.files_skipped += 1;
                        return ErrorChoice::Skip;
                    }
                }
            }
            Err(_) => {
                println!("File skipped.");
                state.files_skipped += 1;
                return ErrorChoice::Skip;
            }
        }
    }
}

/// Port of `decompile_files_recursively`. Returns `false` when aborted.
fn decompile_directory(
    input_root: &Path,
    output_root: &Path,
    rel: &Path,
    arguments: &Arguments,
    progress: &mut dyn Progress,
    state: &mut RunState,
) -> bool {
    let input_dir = input_root.join(rel);
    let output_dir = output_root.join(rel);

    // C++ calls CreateDirectoryA and ignores failures; `create_dir_all`
    // failures surface per-file anyway.
    let _ = std::fs::create_dir_all(&output_dir);

    let read_dir = match std::fs::read_dir(&input_dir) {
        Ok(rd) => rd,
        Err(_) => return true,
    };

    let mut files: Vec<String> = Vec::new();
    let mut folders: Vec<String> = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            folders.push(name);
        } else if arguments.extension_filter.is_empty()
            || arguments.extension_filter == file_extension_lower(&name)
        {
            files.push(name);
        }
    }
    // Deterministic order (the C++ original uses filesystem order).
    files.sort();
    folders.sort();

    for file_name in &files {
        let input_file = input_dir.join(file_name);
        let output_file = output_dir.join(output_file_name(file_name));

        loop {
            match decompile_pipeline(&input_file, &output_file, arguments, progress) {
                Ok(()) => break,
                Err(error) => {
                    // Erase a possibly-active progress bar (C++ does this in
                    // the catch block).
                    progress.end();
                    match handle_decompile_error(&error, &input_file, arguments, state) {
                        ErrorChoice::Retry => continue,
                        ErrorChoice::Skip => break,
                        ErrorChoice::Abort => return false,
                    }
                }
            }
        }
    }

    for folder_name in &folders {
        if !decompile_directory(
            input_root,
            output_root,
            &rel.join(folder_name),
            arguments,
            progress,
            state,
        ) {
            return false;
        }
    }

    true
}

fn main() {
    print(&format!(
        "{}\nljdec v{}",
        util::PROGRAM_NAME,
        env!("CARGO_PKG_VERSION")
    ));

    let args: Vec<String> = std::env::args().skip(1).collect();

    let mut arguments = match parse_arguments(&args) {
        Ok(arguments) => arguments,
        Err(invalid) => {
            print(&format!(
                "Invalid argument: {}\nUse -? to show usage and options.",
                invalid
            ));
            std::process::exit(EXIT_FAILURE);
        }
    };

    if arguments.show_help {
        print_help();
        std::process::exit(EXIT_SUCCESS);
    }

    if arguments.input_path.is_empty() {
        // The C++ original opens a file dialog here; there is no portable
        // equivalent, so require the path as an argument.
        print("No input path specified!");
        print("Use -? to show usage and options.");
        std::process::exit(EXIT_FAILURE);
    }

    let output_path = if arguments.output_path.is_empty() {
        // Default: a `decompiled` folder under the current working directory.
        // (The C++ original used <executable directory>/output, but for a CLI
        // tool the working directory is the intuitive place to drop results;
        // it also works when the binary lives in a read-only install dir.)
        let mut dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        dir.push("decompiled");
        dir
    } else {
        let path = PathBuf::from(&arguments.output_path);
        if !path.exists() {
            print(&format!(
                "Failed to open output path: {}",
                arguments.output_path
            ));
            std::process::exit(EXIT_FAILURE);
        }
        if !path.is_dir() {
            print("Output path is not a folder!");
            std::process::exit(EXIT_FAILURE);
        }
        path
    };

    if !arguments.extension_filter.is_empty() {
        arguments.extension_filter =
            normalize_extension_filter(&arguments.extension_filter);
    }

    let input_path = PathBuf::from(&arguments.input_path);
    if !input_path.exists() {
        print(&format!(
            "Failed to open input path: {}",
            arguments.input_path
        ));
        std::process::exit(EXIT_FAILURE);
    }

    let mut state = RunState { files_skipped: 0 };
    let mut progress = ConsoleProgress::new();

    let success = if input_path.is_dir() {
        decompile_directory(
            &input_path,
            &output_path,
            Path::new(""),
            &arguments,
            &mut progress,
            &mut state,
        )
    } else {
        // Single file: decompiled into the output directory, mirroring the
        // C++ behavior for dropped files. NOTE: the C++ original does not
        // apply the extension filter to a single input file (it is only used
        // when scanning directories).
        // C++ routes single files through decompile_files_recursively, which
        // calls CreateDirectoryA on the output path before writing anything;
        // mirror that so the output dir (default ./decompiled) is created when
        // it does not exist yet.
        let _ = std::fs::create_dir_all(&output_path);
        let file_name = input_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let output_file = output_path.join(output_file_name(&file_name));
        let mut attempt_loop = true;
        let mut ok = true;
        while attempt_loop {
            attempt_loop = false;
            match decompile_pipeline(&input_path, &output_file, &arguments, &mut progress) {
                Ok(()) => {}
                Err(error) => {
                    progress.end();
                    match handle_decompile_error(&error, &input_path, &arguments, &mut state) {
                        ErrorChoice::Retry => attempt_loop = true,
                        ErrorChoice::Skip => {}
                        ErrorChoice::Abort => ok = false,
                    }
                }
            }
        }
        ok
    };

    progress.end();

    if !success {
        print("--------------------");
        print("Aborted!");
        std::process::exit(EXIT_FAILURE);
    }

    let skipped_msg = if state.files_skipped > 0 {
        format!(
            "Failed to decompile {} file{}.\n",
            state.files_skipped,
            if state.files_skipped > 1 { "s" } else { "" }
        )
    } else {
        String::new()
    };
    print("--------------------");
    print(&skipped_msg);
    print("Done!");
}

const EXIT_FAILURE: i32 = 1;
const EXIT_SUCCESS: i32 = 0;

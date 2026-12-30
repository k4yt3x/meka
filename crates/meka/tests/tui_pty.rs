//! The interactive screen, driven through a real pseudo-terminal, and the questions a command
//! asks only of a person at one.
//!
//! Everything else in `tests/` runs Meka with pipes, which the screen refuses: it draws on the
//! alternate screen and reads the keyboard. This owns the master side of a pty, feeds keys whenever
//! the child goes quiet, and reads the screen back through a terminal emulator, so a test asserts
//! on rows as a person would see them rather than on escape sequences.
//!
//! Unix only, and only where the scripted provider (`MEKA_MOCK_PROVIDER`) is compiled in, which a
//! release build does without the `mock-provider` feature.
#![cfg(all(unix, any(debug_assertions, feature = "mock-provider")))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "a test panics on failure by design"
)]

use std::{
    ffi::CString,
    os::{fd::RawFd, unix::ffi::OsStrExt},
    time::{Duration, Instant},
};

use base64::Engine as _;
use support::Install;

#[path = "harness/support.rs"]
mod support;

const ROWS: u16 = 40;
const COLUMNS: u16 = 100;

/// Ends an input that is keys pressed and no line, so no Enter follows it: for keys longer than
/// one byte pressed where Enter is an answer.
const KEYS_ONLY: char = '\0';

/// Opens and closes the row text an input waits for: `"{AWAITED}row text{AWAITED}keys"` is sent
/// only once a row of the screen holds `row text`, for what shows when another process is ready
/// and not when the screen has gone quiet.
const AWAITED: char = '\u{1}';

/// Opens an input meant for the turn still running, `"{INTO_THE_TURN}keys"`: typed once the screen
/// has stood still, its working row turning or not. An input that names neither this nor a row to
/// wait for waits for the turn to end as well, since a turn can stand still for longer than the
/// quiet window.
const INTO_THE_TURN: char = '\u{2}';

/// The row text `line` waits for and the keys it then sends, for an input that names one.
fn awaited(line: &str) -> Option<(&str, &str)> {
    line.strip_prefix(AWAITED)?.split_once(AWAITED)
}

/// `cells` as the screen size the emulator takes, which is never zero.
fn screen_size(cells: u16) -> std::num::NonZeroU16 {
    std::num::NonZeroU16::new(cells).expect("a screen is at least one cell")
}

/// The padding row above the words of a sent prompt or of the composer, as the default half row
/// draws it across the screen.
fn half_row_above() -> String {
    "▄".repeat(usize::from(COLUMNS))
}

/// The padding row below the words, as the default half row draws it across the screen.
fn half_row_below() -> String {
    "▀".repeat(usize::from(COLUMNS))
}

fn screen_install(permission: &str, extra_display: &str, extra_tables: &str) -> Install {
    let install = Install::new();
    install.write_config(&format!(
        "default_profile = \"default\"\n\n\
         [permissions]\ndefault = \"{permission}\"\nenabled = [\"{permission}\"]\n\n\
         [display]\n{extra_display}\n\
         [accounts.default]\nbackend = \"openai-chat-completions\"\n\
         base_url = \"http://127.0.0.1:9/\"\n\n\
         [profiles.default]\naccount = \"default\"\nmodel = \"mock-model\"\n{extra_tables}"
    ));
    install
}

/// What the screen showed just before each input was sent, in order. The screen rows are
/// trimmed on the right, and trailing blank rows are dropped.
type Screens = Vec<Vec<String>>;

/// Run one interactive session with `script`, sending `inputs` one at a time whenever the child
/// has been quiet for a moment, and return the screen as it stood before each.
fn run_screen(install: &Install, script: &str, inputs: &[&str]) -> Screens {
    install.write_script(script);
    drive(install, inputs)
}

/// The screen before the last input, which is the one every test ends with.
fn final_screen(screens: &Screens) -> &[String] {
    screens.last().expect("at least one input was sent")
}

fn drive(install: &Install, inputs: &[&str]) -> Screens {
    drive_run(install, inputs, false).screens
}

/// What one driven session came to.
struct Run {
    screens: Screens,
    /// The terminal as each of `screens` stood, for what a row's text does not say: the colors of
    /// its cells.
    terminals: Vec<vt100::Screen>,
    /// The status the child exited with on its own by the time the driver gave up on it, or
    /// `None` when it had to be killed.
    exit: Option<i32>,
    /// Whether the child asked the terminal for the kitty keyboard protocol's disambiguated
    /// keys, which it does only where the terminal says it speaks it.
    enhanced: bool,
    /// The last text the child put on the terminal's clipboard, through OSC 52.
    clipboard: Option<String>,
    /// The terminal as the child left it, its screen given back: what it printed on the way out.
    left: Vec<String>,
    /// Every byte the child wrote to the terminal.
    output: Vec<u8>,
}

/// [`drive`], with the terminal answering the child's keyboard protocol query as one that speaks
/// it when `kitty` is set, and as one that does not otherwise.
fn drive_run(install: &Install, inputs: &[&str], kitty: bool) -> Run {
    drive_run_with(install, &["-r"], inputs, kitty)
}

/// [`drive_run`], with `args` on Meka's command line in place of the `-r` every other test runs
/// with.
fn drive_run_with(install: &Install, args: &[&str], inputs: &[&str], kitty: bool) -> Run {
    drive_run_sized(install, args, inputs, kitty, COLUMNS)
}

/// [`drive_run_with`] on a terminal `columns` wide, for what only shows at a width the default
/// does not reach.
fn drive_run_sized(
    install: &Install,
    args: &[&str],
    inputs: &[&str],
    kitty: bool,
    columns: u16,
) -> Run {
    forked(install, args, columns, |master| {
        pump(master, inputs, kitty, columns)
    })
}

/// A command that asks at the terminal and draws no screen, driven as [`drive`] drives one that
/// does: with no bottom row to wait for, each input goes out once the terminal stands still.
fn drive_command(install: &Install, args: &[&str], inputs: &[&str]) -> Run {
    forked(install, args, COLUMNS, |master| {
        pump_from(master, inputs, false, COLUMNS, true)
    })
}

/// Meka run with `args` on a pty `columns` wide, `pump` reading its master for as long as it
/// wants the child, which is then reaped.
fn forked(install: &Install, args: &[&str], columns: u16, pump: impl FnOnce(RawFd) -> Run) -> Run {
    let mut master: RawFd = -1;
    let size = libc::winsize {
        ws_row: ROWS,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let prepared = PreparedExec::meka(install, args);
    // SAFETY: `forkpty` with a null termios and a sized window is the documented way to get a pty
    // pair plus a child. The child branch below does nothing but `exec`, which is the one thing
    // that is defined after `fork` in a threaded process.
    let pid = unsafe {
        libc::forkpty(
            &mut master,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &size as *const libc::winsize as *mut libc::winsize,
        )
    };
    assert!(pid >= 0, "forkpty failed");
    if pid == 0 {
        // SAFETY: the child of a threaded process, so only what `PreparedExec::exec` promises.
        unsafe { prepared.exec() }
    }
    keep_master_here(master);
    let mut run = pump(master);
    // SAFETY: `master` is the fd `forkpty` handed back and is still open here, and `pid` is the
    // child it forked, reaped here and nowhere else.
    run.exit = unsafe {
        libc::close(master);
        let mut status = 0;
        if libc::waitpid(pid, &mut status, libc::WNOHANG) == pid {
            Some(if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else {
                -1
            })
        } else {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, &mut status, 0);
            None
        }
    };
    run
}

/// Keep the pty's master out of every child this process forks from here on: `forkpty` hands it
/// back without close-on-exec, and tests fork in parallel, so another test's child would carry
/// a copy of it and keep that terminal open past the close that is meant to hang it up.
fn keep_master_here(master: RawFd) {
    // SAFETY: `master` is the fd `forkpty` just handed back.
    let flagged = unsafe { libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC) };
    assert!(flagged == 0, "close-on-exec on the master");
}

/// A `meka` command line with everything its exec needs laid out ahead of the fork: the child of
/// a threaded process may allocate nothing and take no lock between the fork and the exec, since
/// a lock another thread held at the fork is held forever in the child. Two tests forking at the
/// same instant are enough to hit that, and the child then hangs before `meka` ever runs.
struct PreparedExec {
    program: CString,
    directory: CString,
    /// One past the highest descriptor the child closes, read ahead of the fork since the child
    /// may not ask: the soft limit, within bounds, as a test process holds a few hundred at most
    /// and a limit in the millions would have the child closing for a while.
    descriptors: libc::c_int,
    /// Owned by the two vectors below the pointers, which point into them.
    _arguments: Vec<CString>,
    _environment: Vec<CString>,
    argv: Vec<*const libc::c_char>,
    envp: Vec<*const libc::c_char>,
}

impl PreparedExec {
    fn meka(install: &Install, args: &[&str]) -> Self {
        let mut command = support::meka();
        command
            .args(args)
            .current_dir(install.work_dir())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("TERM", "xterm-256color")
            // The sandbox advisories are facts about the kernel the suite runs on, and would be
            // rows of their own on the screen. The two `rmcp` directives are Meka's defaults,
            // restated because `RUST_LOG` replaces the filter outright.
            .env(
                "RUST_LOG",
                "warn,meka_base::sandbox=error,rmcp::transport::common::client_side_sse=error,\
                 rmcp::transport::worker=off",
            );
        install.env(&mut command);
        let c_string = |text: &std::ffi::OsStr| CString::new(text.as_bytes()).expect("no NUL");
        let arguments: Vec<CString> = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(c_string)
            .collect();
        let environment: Vec<CString> = command
            .get_envs()
            .filter_map(|(key, value)| {
                let mut pair = key.to_os_string();
                pair.push("=");
                pair.push(value?);
                Some(c_string(&pair))
            })
            .collect();
        let with_end = |strings: &[CString]| -> Vec<*const libc::c_char> {
            strings
                .iter()
                .map(|string| string.as_ptr())
                .chain(std::iter::once(std::ptr::null()))
                .collect()
        };
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `getrlimit` writes the struct it is given.
        let read = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
        assert!(read == 0, "the descriptor limit");
        Self {
            descriptors: libc::c_int::try_from(limit.rlim_cur)
                .unwrap_or(libc::c_int::MAX)
                .clamp(1024, 65_536),
            program: c_string(command.get_program()),
            directory: c_string(install.work_dir().as_os_str()),
            argv: with_end(&arguments),
            envp: with_end(&environment),
            _arguments: arguments,
            _environment: environment,
        }
    }

    /// Replace the process with the command. Only `close`, `chdir`, `execve` and `_exit`, each
    /// async-signal-safe, which is what makes this callable in the child of a threaded process.
    /// Every descriptor past the three standard ones is closed first: a master another test
    /// opened between its `forkpty` and its close-on-exec flag would otherwise ride along.
    ///
    /// # Safety
    ///
    /// Call only in a child just forked from this process; it never returns.
    unsafe fn exec(&self) -> ! {
        // SAFETY: the strings and pointer arrays were laid out before the fork and are
        // NUL-terminated; nothing here allocates.
        unsafe {
            for descriptor in 3..self.descriptors {
                libc::close(descriptor);
            }
            libc::chdir(self.directory.as_ptr());
            libc::execve(
                self.program.as_ptr(),
                self.argv.as_ptr(),
                self.envp.as_ptr(),
            );
            libc::_exit(127)
        }
    }
}

/// Read the master side into a terminal emulator, snapshotting the screen and sending the next
/// input whenever the child falls quiet: the first once the screen has drawn its bottom row, and
/// one that waits for no row once no turn runs, unless it is meant for the turn. Answers the
/// child's keyboard protocol query the way a terminal would, since crossterm waits two seconds for
/// the answer, and reports whether the child then asked for the protocol.
fn pump(master: RawFd, inputs: &[&str], kitty: bool, columns: u16) -> Run {
    pump_from(master, inputs, kitty, columns, false)
}

/// [`pump`] for a screen an earlier pump has seen drawn: this pump's emulator sees only the cells
/// that change from here on, so its first input waits for no bottom row.
fn pump_again(master: RawFd, inputs: &[&str]) -> Run {
    pump_from(master, inputs, false, COLUMNS, true)
}

/// [`pump`], told whether the screen has already drawn its bottom row.
fn pump_from(master: RawFd, inputs: &[&str], kitty: bool, columns: u16, drawn: bool) -> Run {
    let mut drawn = drawn;
    let mut parser = vt100::Parser::new(screen_size(ROWS), screen_size(columns), 0);
    let mut screens = Vec::new();
    let mut terminals = Vec::new();
    let mut enhanced = false;
    let mut raw: Vec<u8> = Vec::new();
    let mut pending: Vec<&str> = inputs.to_vec();
    pending.reverse();
    let mut buffer = [0u8; 65536];
    let mut last_activity = Instant::now();
    // Quiet is the screen standing still, not the child writing nothing: the status row counts
    // the seconds of a turn and the working row turns its spinner, so bytes keep coming while
    // the agent works. The last row is left out of the comparison and the working row is read
    // as one row for that reason.
    let mut settled = settled_rows(&parser);
    // The first send waits longer: the child has a store to migrate before it draws anything.
    let mut quiet_needed = Duration::from_millis(2500);
    let deadline = Instant::now() + Duration::from_secs(90);

    while Instant::now() < deadline {
        // SAFETY: `master` is open, and the buffer outlives the call.
        let read = unsafe {
            let mut poll = libc::pollfd {
                fd: master,
                events: libc::POLLIN,
                revents: 0,
            };
            if libc::poll(&mut poll, 1, 250) > 0 && poll.revents & libc::POLLIN != 0 {
                libc::read(master, buffer.as_mut_ptr().cast(), buffer.len())
            } else {
                -1
            }
        };
        if read > 0 {
            let chunk = &buffer[..read as usize];
            if chunk.windows(4).any(|window| window == b"\x1b[?u") {
                // The flags report says "I speak it"; the device attributes alone say "I do not".
                let answer: &[u8] = if kitty {
                    b"\x1b[?0u\x1b[?1;2c"
                } else {
                    b"\x1b[?1;2c"
                };
                write_all(master, answer);
            }
            if chunk.windows(5).any(|window| window == b"\x1b[>1u") {
                enhanced = true;
            }
            raw.extend_from_slice(chunk);
            parser.process(chunk);
            let now = settled_rows(&parser);
            if now != settled {
                settled = now;
                last_activity = Instant::now();
            }
        } else if read == 0 {
            break;
        }
        // Judged whether or not bytes arrived: the working row's spinner has the child writing
        // every frame of a turn, and a capture mid-turn is what some tests are for.
        if last_activity.elapsed() > quiet_needed {
            let rows = rows_of(&parser);
            // The screen draws only once it has made the terminal raw: a line typed sooner meets
            // the line discipline, which turns its Enter into a line feed.
            drawn = drawn || rows.last().is_some_and(|row| is_bottom_row(row));
            let ready = match pending.last() {
                None => true,
                Some(_) if !drawn => false,
                Some(line) => match awaited(line) {
                    Some((row_text, _)) => rows.iter().any(|row| row.contains(row_text)),
                    None => {
                        line.starts_with(INTO_THE_TURN)
                            || !rows.iter().any(|row| is_working_row(row))
                    }
                },
            };
            if !ready {
                continue;
            }
            match pending.pop() {
                Some(line) => {
                    screens.push(rows);
                    terminals.push(parser.screen().clone());
                    let line = awaited(line).map_or(line, |(_, keys)| keys);
                    let line = line.strip_prefix(INTO_THE_TURN).unwrap_or(line);
                    let (line, keys_only) = match line.strip_suffix(KEYS_ONLY) {
                        Some(keys) => (keys, true),
                        None => (line, false),
                    };
                    write_all(master, line.as_bytes());
                    // A lone control byte is a keystroke, not a line, and a paste is no Enter.
                    let pasted = line.starts_with("\x1b[200~") && line.ends_with("\x1b[201~");
                    if !keys_only
                        && !pasted
                        && (line.len() > 1 || !line.starts_with(|c: char| c.is_control()))
                    {
                        write_all(master, b"\r");
                    }
                    last_activity = Instant::now();
                    quiet_needed = Duration::from_millis(1500);
                }
                // Everything sent and the child has gone quiet: it has exited or is idle, and
                // either way there is nothing left to capture.
                None if last_activity.elapsed() > Duration::from_secs(4) => break,
                None => {}
            }
        }
    }
    Run {
        screens,
        terminals,
        exit: None,
        enhanced,
        clipboard: last_clipboard_write(&raw),
        left: rows_of(&parser),
        output: raw,
    }
}

/// The text of the last OSC 52 clipboard write in `output`, as a terminal would have taken it.
fn last_clipboard_write(output: &[u8]) -> Option<String> {
    let marker = b"\x1b]52;c;";
    let start = output
        .windows(marker.len())
        .rposition(|window| window == marker)?
        + marker.len();
    let end = output[start..].iter().position(|&byte| byte == 0x07)? + start;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&output[start..end])
        .ok()?;
    String::from_utf8(decoded).ok()
}

/// Every row but the last, which is the status row while the composer is up.
fn settled_rows(parser: &vt100::Parser) -> Vec<String> {
    parser
        .screen()
        .rows(0, parser.screen().size().1.get())
        .take(usize::from(ROWS) - 1)
        .map(|row| row.trim_end().to_string())
        // The working row turns its spinner and counts its seconds for as long as the agent
        // works; for the quiet's purposes it is one row.
        .map(|row| {
            if is_working_row(&row) {
                "<working>".to_string()
            } else {
                row
            }
        })
        .collect()
}

/// Whether `row` is the working row above the composer: it opens with the spinner, or stands
/// still as a wait while the turn is the user's to answer.
fn is_working_row(row: &str) -> bool {
    row.starts_with("• Waiting for your answer")
        || row
            .chars()
            .next()
            .is_some_and(|glyph| "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏".contains(glyph))
}

/// Whether `row` is what the screen draws at its bottom once it is up: the status row under the
/// composer, the permission level first or the shell mode's label in its place.
fn is_bottom_row(row: &str) -> bool {
    let Some(facts) = row.strip_prefix("  ") else {
        return false;
    };
    facts.starts_with("Run command in shell")
        || ["none", "read", "workspace", "unrestricted"]
            .iter()
            .any(|level| {
                facts
                    .strip_prefix(level)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
            })
}

fn rows_of(parser: &vt100::Parser) -> Vec<String> {
    let mut rows: Vec<String> = parser
        .screen()
        .rows(0, parser.screen().size().1.get())
        .map(|row| row.trim_end().to_string())
        .collect();
    while rows.last().is_some_and(String::is_empty) {
        rows.pop();
    }
    rows
}

fn write_all(fd: RawFd, bytes: &[u8]) {
    let mut written = 0;
    while written < bytes.len() {
        // SAFETY: writing a sub-slice of a live buffer to an open fd.
        let count =
            unsafe { libc::write(fd, bytes[written..].as_ptr().cast(), bytes.len() - written) };
        if count <= 0 {
            return;
        }
        written += count as usize;
    }
}

/// The rows `first..=last` are a block of their own: exactly one blank row above and one below,
/// with a row of content beyond each.
fn assert_set_off_by_one_blank(rows: &[String], first: usize, last: usize, what: &str) {
    assert!(
        first >= 2 && rows[first - 1].is_empty() && !rows[first - 2].is_empty(),
        "{what}: exactly one blank above it: {rows:#?}"
    );
    assert!(
        rows.get(last + 1).is_some_and(String::is_empty)
            && rows.get(last + 2).is_some_and(|row| !row.is_empty()),
        "{what}: exactly one blank below it: {rows:#?}"
    );
}

const TWO_TURNS: &str = r#"[
 [{"type":"text","text":"First answer."},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"tool_use_start","id":"t1","name":"schedule_list"},
  {"type":"tool_use_end","input":{}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"Second answer."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;

/// The driver's own rule: a line that waits for no row is typed once no turn runs, so a turn that
/// stands still for longer than the quiet window is not cut short by the line after it.
#[test]
fn a_line_that_waits_for_nothing_is_typed_once_the_turn_has_ended() {
    let install = screen_install("read", "", "");
    let screens = run_screen(
        &install,
        r#"[
 [{"type":"text","text":"Starting."},
  {"type":"sleep","ms":4000},
  {"type":"text","text":" HELD_ANSWER"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#,
        &["go", "/exit"],
    );
    let typed_at = &screens[1];
    assert!(
        typed_at
            .iter()
            .any(|row| row.ends_with("Starting. HELD_ANSWER"))
            && !typed_at.iter().any(|row| is_working_row(row)),
        "`/exit` was typed while the turn ran: {typed_at:#?}"
    );
}

const TWO_WRITES: &str = r#"[
 [{"type":"tool_use_start","id":"t1","name":"file_write"},
  {"type":"tool_use_end","input":{"path":"a.txt","content":"a"}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"wrote a"},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"tool_use_start","id":"t2","name":"file_write"},
  {"type":"tool_use_end","input":{"path":"b.txt","content":"b"}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"wrote b"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;

/// The shape every other case is a variation on: the prompt in its block, the answer under
/// it, and the composer and status row at the bottom. `/approvals on` flips the switch for the
/// session and writes it to the row, where a resume from any host and a scheduled fire read it.
#[test]
fn a_turn_draws_the_prompt_and_its_answer_above_the_composer() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &["/approvals on", "hi", "/exit"]);
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row == "• Approvals set to: on"),
        "the switch is confirmed on screen: {rows:#?}"
    );
    let prompt = rows
        .iter()
        .position(|row| row == "▎ hi")
        .unwrap_or_else(|| panic!("the prompt in its block: {rows:#?}"));
    let answer = rows
        .iter()
        .position(|row| row == "  First answer.")
        .unwrap_or_else(|| panic!("the answer: {rows:#?}"));
    assert!(
        prompt < answer,
        "the answer sits under the prompt: {rows:#?}"
    );
    let closed = rows
        .iter()
        .position(|row| row.starts_with("• Finished at ") && row.contains(" after "))
        .unwrap_or_else(|| panic!("the row that closes the turn: {rows:#?}"));
    assert!(
        answer < closed,
        "the turn closes under its answer: {rows:#?}"
    );
    assert!(
        rows.last()
            .is_some_and(|row| row.starts_with("  read · default · ~/")),
        "the status row under the composer names the level, the profile and the path: {rows:#?}"
    );
    let connection = rusqlite::Connection::open(install.database()).expect("open the store");
    let recorded: i64 = connection
        .query_row("SELECT approvals FROM sessions", [], |row| row.get(0))
        .expect("exactly one session row");
    assert_eq!(recorded, 1, "the row carries the switch");
}

/// `[display].prompt_padding` pads the composer and a sent prompt alike: by default with a half
/// row of gray on each side, the bar beside the words alone; `full` with a whole row the bar runs
/// down; `none` with nothing.
#[test]
fn prompt_padding_pads_the_composer_and_a_sent_prompt_alike() {
    // The rows above and below the prompt, and the composer's three rows over the status row.
    let shape = |extra_display: &str| {
        let install = screen_install("read", extra_display, "");
        let screens = run_screen(&install, TWO_TURNS, &["hi", "/exit"]);
        let rows = final_screen(&screens).to_vec();
        let prompt = rows
            .iter()
            .position(|row| row == "▎ hi")
            .unwrap_or_else(|| panic!("the prompt in its block: {rows:#?}"));
        let around = [prompt.wrapping_sub(1), prompt + 1].map(|at| rows.get(at).cloned());
        let composer: Vec<String> = rows.iter().rev().skip(1).take(3).rev().cloned().collect();
        (around, composer, rows)
    };
    let (around, composer, rows) = shape("");
    assert_eq!(
        around,
        [Some(half_row_above()), Some(half_row_below())],
        "by default a half row of the block above and below the words: {rows:#?}"
    );
    assert_eq!(
        composer,
        [half_row_above(), "▎".to_string(), half_row_below()],
        "the composer the same, the bar beside its words alone: {rows:#?}"
    );
    let (around, composer, rows) = shape("prompt_padding = \"full\"");
    assert_eq!(
        around,
        [Some("▎".to_string()), Some("▎".to_string())],
        "full, a whole row the bar runs down: {rows:#?}"
    );
    assert_eq!(
        composer,
        ["▎", "▎", "▎"],
        "the composer the same: {rows:#?}"
    );
    let (around, composer, rows) = shape("prompt_padding = \"none\"");
    assert!(
        around.iter().all(|row| row.as_deref() != Some("▎")
            && !row
                .as_deref()
                .is_some_and(|row| row.starts_with(['▄', '▀']))),
        "none, the words alone: {rows:#?}"
    );
    assert_eq!(composer[2], "▎", "the composer one row: {rows:#?}");
    assert!(
        !composer[1].starts_with(['▎', '▄', '▀']),
        "nothing of the block above the composer's words: {rows:#?}"
    );
}

/// The completion list sits on the composer's top edge, so while it is open the composer's top
/// padding row is whole, the bar running up it, rather than leaving the terminal's half between
/// the list and the block.
#[test]
fn the_completion_list_sits_on_a_whole_padding_row() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &[
        "\x1b[200~/pro\x1b[201~",
        "\x15",
        "/exit",
    ]);
    let listing = &screens[1];
    let composer = listing.len().saturating_sub(4);
    assert!(
        listing[composer - 1].starts_with("  /pro")
            && listing[composer] == "▎"
            && listing[composer + 1] == "▎ /pro"
            && listing[composer + 2] == half_row_below(),
        "the list on a whole top row, the bottom row still half: {listing:#?}"
    );
}

/// `a` at the approval prompt allows the tool until the session ends: the second call to it is not
/// put to the user, and both writes land. Driven through the terminal because the answer travels
/// from the screen back to the session, and only the real channel proves it gets there as a sticky
/// decision rather than a bare yes.
#[test]
fn an_always_answer_at_the_approval_prompt_covers_the_next_call_to_the_tool() {
    let install = screen_install("read", "", "");
    let always = format!("{INTO_THE_TURN}a");
    let screens = run_screen(&install, TWO_WRITES, &[
        "/approvals on",
        "write a",
        &always,
        "write b",
        "/exit",
    ]);
    let asked = &screens[2];
    assert!(
        asked.iter().any(|row| row == "  └ content: a")
            && asked
                .iter()
                .any(|row| row.contains("Allow for the session  a")),
        "the prompt shows the call's arguments as a tree and offers the sticky answers: \
         {asked:#?}"
    );
    assert!(
        !asked.iter().any(|row| row.starts_with("  read ")),
        "the prompt replaces the composer and the status row: {asked:#?}"
    );
    let rows = final_screen(&screens);
    let recorded = rows
        .iter()
        .filter(|row| row.contains("file_write allowed"))
        .count();
    assert_eq!(
        recorded, 1,
        "the first write is put to the user and the second is covered by `a`: {rows:#?}"
    );
    assert!(
        rows.iter()
            .any(|row| row == "• file_write allowed for the session"),
        "the decision is one row on the transcript: {rows:#?}"
    );
    assert!(
        rows.iter().any(|row| row == "• file_write a.txt  +1 -0")
            && rows.iter().any(|row| row == "  └ 1 + a"),
        "the write draws what it changed as a diff, counted on its row: {rows:#?}"
    );
    let work = install.root().join("work");
    assert!(work.join("a.txt").exists(), "the approved write ran");
    assert!(
        work.join("b.txt").exists(),
        "the second write ran without a question: {rows:#?}"
    );
}

/// An approval prompt whose arguments are longer than the panel is read in full before it is
/// answered: PgDn scrolls the arguments under the call's row and over the answers, the footer
/// says how much is out of view, and the arrows still move the pick, so the last line of a long
/// write is on screen when the answer is given.
#[test]
fn a_long_approval_prompt_scrolls_to_its_last_argument() {
    let content: String = (1..=60).map(|n| format!("line {n:02}\\n")).collect();
    let script = format!(
        r#"[[{{"type":"tool_use_start","id":"t1","name":"file_write"}},
  {{"type":"tool_use_end","input":{{"path":"big.txt","content":"{content}"}}}},
  {{"type":"message_end","stop_reason":"tool_use"}}],
 [{{"type":"text","text":"not written"}},
  {{"type":"message_end","stop_reason":"end_turn"}}]]"#
    );
    let install = screen_install("read", "", "");
    let page_down = format!("{INTO_THE_TURN}{}{KEYS_ONLY}", "\x1b[6~".repeat(10));
    // Down twice and Enter: the third answer, which denies.
    let deny = format!("{INTO_THE_TURN}\x1b[B\x1b[B");
    let screens = run_screen(&install, &script, &[
        "/approvals on",
        "write it",
        &page_down,
        &deny,
        "/exit",
    ]);
    let asked = &screens[2];
    let footer = asked.last().expect("the panel's footer");
    assert!(
        asked.iter().any(|row| row.ends_with("line 01"))
            && !asked.iter().any(|row| row.ends_with("line 60"))
            && footer.contains("PgUp PgDn to scroll")
            && footer.ends_with(" below"),
        "the prompt opens on the top of the arguments and says more is below: {asked:#?}"
    );
    let paged = &screens[3];
    let footer = paged.last().expect("the panel's footer");
    assert!(
        paged.iter().any(|row| row.ends_with("line 60"))
            && paged.iter().any(|row| row.starts_with("• file_write"))
            && paged.iter().any(|row| row == "  Allow                  y")
            && footer.contains(" above")
            && !footer.contains(" below"),
        "paging reaches the last line with the call and the answers still in view: {paged:#?}"
    );
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row == "• file_write denied"),
        "the arrows moved the pick under the scrolled arguments: {rows:#?}"
    );
    assert!(
        !install.root().join("work").join("big.txt").exists(),
        "the denied write did not run"
    );
}

/// A server that asks for a URL to be opened asks under its own name, with the URL in view
/// however long the message it sends with it: the URL, as parsed, is what the answer opens, and
/// it stands ahead of the message, which is the server's to make as long as it likes.
#[test]
fn a_url_question_keeps_its_asker_and_its_url_ahead_of_a_long_message() {
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../meka-mcp/tests/fixtures/mcp_stub_server.py"
    );
    let server = tempfile::tempdir().expect("a directory for the server's state");
    let state = server.path().join("state.json");
    let message: Vec<String> = (1..=40)
        .map(|n| format!("Sentence {n} of a message the server made long."))
        .collect();
    let elicit = serde_json::json!({
        "message": message.join(" "),
        "url": "HTTPS://Example.test/authorize?state=abc",
    });
    std::fs::write(
        &state,
        serde_json::json!({"tools": ["search"], "elicit": elicit}).to_string(),
    )
    .expect("write the server's state");
    // The grace is how long a turn waits for a server still connecting: the server is a process
    // of its own, and on a loaded runner it is not up within the default three seconds.
    let install = screen_install(
        "unrestricted",
        "",
        &format!(
            "\n[mcp]\ndeferral = \"eager\"\ngrace = \"60s\"\n\n[[mcp.servers]]\nname = \
             \"forms\"\ntransport = \"stdio\"\ncommand = \"python3\"\nargs = [{fixture:?}, {:?}]\n",
            state.to_string_lossy()
        ),
    );
    let script = r#"[[{"type":"tool_use_start","id":"t1","name":"mcp__forms__search"},
  {"type":"tool_use_end","input":{}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"done"},
  {"type":"message_end","stop_reason":"end_turn"}]]"#;
    // Esc declines, once the server has asked: it is a process of its own and may be slow to
    // start.
    let decline = format!("{AWAITED}• MCP server 'forms':{AWAITED}\x1b");
    let screens = run_screen(&install, script, &["ask", &decline, "/exit"]);
    let asked = &screens[1];
    let heading = asked
        .iter()
        .position(|row| row == "• MCP server 'forms':")
        .unwrap_or_else(|| panic!("the question names who asks: {asked:#?}"));
    assert_eq!(
        asked.get(heading + 1).map(String::as_str),
        Some("  https://example.test/authorize?state=abc"),
        "the URL, as it is opened, stands first: {asked:#?}"
    );
    assert!(
        asked
            .last()
            .is_some_and(|footer| footer.ends_with(" below")),
        "the message runs on past the panel: {asked:#?}"
    );
}

/// A form whose message runs past its rows takes the page keys, which scroll the message under
/// the server's name; one that shows all of its message leaves them to the transcript, so what
/// led to the question can be read from the keyboard before it is answered.
#[test]
fn a_form_takes_the_page_keys_only_while_its_message_runs_past_its_rows() {
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../meka-mcp/tests/fixtures/mcp_stub_server.py"
    );
    let asked_by = "• MCP server 'forms':";
    // The screen as the question opened, and after `key` was pressed under it.
    let pressed = |message: &str, key: &str| {
        let server = tempfile::tempdir().expect("a directory for the server's state");
        let state = server.path().join("state.json");
        let elicit = serde_json::json!({
            "message": message,
            "schema": {"type": "object", "properties": {"name": {"type": "string"}}},
        });
        std::fs::write(
            &state,
            serde_json::json!({"tools": ["search"], "elicit": elicit}).to_string(),
        )
        .expect("write the server's state");
        // The grace is how long a turn waits for a server still connecting: the server is a
        // process of its own, and on a loaded runner it is not up within the default three
        // seconds.
        let install = screen_install(
            "unrestricted",
            "",
            &format!(
                "\n[mcp]\ndeferral = \"eager\"\ngrace = \"60s\"\n\n[[mcp.servers]]\nname = \
                 \"forms\"\ntransport = \"stdio\"\ncommand = \"python3\"\nargs = [{fixture:?}, \
                 {:?}]\n",
                state.to_string_lossy()
            ),
        );
        // Sixty rows of reply ahead of the call, so the transcript holds more than its rows.
        let reply: String = (1..=60).map(|n| format!("- item {n:02}\\n")).collect();
        let script = format!(
            r#"[[{{"type":"text","text":"{reply}"}},
  {{"type":"tool_use_start","id":"t1","name":"mcp__forms__search"}},
  {{"type":"tool_use_end","input":{{}}}},
  {{"type":"message_end","stop_reason":"tool_use"}}],
 [{{"type":"text","text":"done"}},
  {{"type":"message_end","stop_reason":"end_turn"}}]]"#
        );
        let key = format!("{AWAITED}{asked_by}{AWAITED}{key}{KEYS_ONLY}");
        // Esc declines.
        let decline = format!("{INTO_THE_TURN}\x1b");
        let mut screens = run_screen(&install, &script, &["ask", &key, &decline, "/exit"]);
        let after = screens.swap_remove(2);
        (screens.swap_remove(1), after)
    };
    let shows = |screen: &[String], text: &str| screen.iter().any(|row| row.contains(text));

    let long: Vec<String> = (1..=40)
        .map(|n| format!("Sentence {n} of a message the server made long."))
        .collect();
    // What a question says of the keys that scroll it, where it says so.
    let scrolls = "PgUp PgDn to scroll";
    let (asked, paged) = pressed(&long.join(" "), "\x1b[6~");
    assert!(
        shows(&asked, asked_by) && shows(&asked, scrolls) && !shows(&asked, " above"),
        "a message longer than the question opens at its top and says how it scrolls: {asked:#?}"
    );
    assert!(
        shows(&paged, asked_by) && shows(&paged, " above") && shows(&paged, "item 60"),
        "PgDn scrolls the message under the server's name and leaves the transcript: {paged:#?}"
    );

    let (asked, paged) = pressed("Name?", "\x1b[5~");
    assert!(
        shows(&asked, asked_by) && shows(&asked, "item 60") && !shows(&asked, scrolls),
        "a message that fits names no key: {asked:#?}"
    );
    assert!(
        shows(&paged, asked_by) && !shows(&paged, "item 60"),
        "PgUp scrolls the transcript while the question stays: {paged:#?}"
    );
}

/// `always` answers for the rest of the session it was given in, and `/fork` moves the screen
/// into another session: the same tool is put to the user again in the copy.
#[test]
fn an_always_answer_does_not_survive_a_fork() {
    let install = screen_install("read", "", "");
    let (always, allow) = (format!("{INTO_THE_TURN}a"), format!("{INTO_THE_TURN}y"));
    let screens = run_screen(&install, TWO_WRITES, &[
        "/approvals on",
        "write a",
        &always,
        "/fork",
        "write b",
        &allow,
        "/exit",
    ]);
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row.contains("Forked session")),
        "the fork has to have happened for the rest to mean anything: {rows:#?}"
    );
    // Counted from the fork on: the first answer's row was said while its turn ran, and the
    // reload into the copy lets it go for the replay of the log, which records none.
    let recorded = rows
        .iter()
        .skip_while(|row| !row.contains("Forked session"))
        .filter(|row| row.contains("file_write allowed"))
        .count();
    assert_eq!(
        recorded, 1,
        "the write in the copy is put to the user again, since `always` was given in the \
         original: {rows:#?}"
    );
    let work = install.root().join("work");
    assert!(work.join("a.txt").exists(), "the approved write ran");
    assert!(
        work.join("b.txt").exists(),
        "and so did the one approved in the copy: {rows:#?}"
    );
}

/// A scheduled fire is announced above the reply it triggers, as a stage direction naming the
/// schedule and the opening of its prompt, so the answer that appears while the user is idle is not
/// the model speaking unprompted. The prompt the model is given is not echoed, the way no tool's
/// output is.
#[test]
fn a_scheduled_fire_is_announced_as_a_stage_direction_above_its_reply() {
    const SCHEDULE_THEN_FIRE: &str = r#"[
 [{"type":"tool_use_start","id":"t1","name":"schedule_create"},
  {"type":"tool_use_end","input":{"prompt":"SCREEN_DELIVERED_MARKER","at":"1s"}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"scheduled"},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"text","text":"SCREEN_SCHEDULED_REPLY"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let install = screen_install("read", "", "\n[schedule]\npoll_interval = \"200ms\"\n");
    let screens = run_screen(&install, SCHEDULE_THEN_FIRE, &["remind me", "/exit"]);
    let rows = final_screen(&screens);
    let announced = rows
        .iter()
        .position(|row| {
            row.starts_with("• Schedule ") && row.ends_with(" fired: SCREEN_DELIVERED_MARKER")
        })
        .unwrap_or_else(|| panic!("the fire is a stage direction naming the schedule: {rows:#?}"));
    let replied = rows
        .iter()
        .position(|row| row.contains("SCREEN_SCHEDULED_REPLY"))
        .unwrap_or_else(|| panic!("the fire's reply must reach the screen: {rows:#?}"));
    assert!(
        announced < replied,
        "the direction is above the reply it accounts for: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains("[Schedule")),
        "the model's prompt is not echoed: {rows:#?}"
    );
    assert_set_off_by_one_blank(rows, announced, announced, "the fire's direction");
}

/// The screen checks a schedule while a turn runs: a fire due while the turn is held in a tool
/// call is queued then and read behind the call's results, said as a stage direction where it
/// lands, and the turn goes on to its reply with no turn of the fire's own.
#[test]
fn a_fire_due_during_a_turn_is_read_at_the_round_it_lands_behind() {
    const HELD: &str = r#"[
 [{"type":"tool_use_start","id":"t1","name":"schedule_create"},
  {"type":"tool_use_end","input":{"prompt":"SCREEN_FIRE_MARKER","at":"2s"}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"tool_use_start","id":"t2","name":"shell_execute"},
  {"type":"tool_use_end","input":{"command":"while [ ! -e released ]; do sleep 0.05; done"}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"SCREEN_FIRE_REPLY"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let install = screen_install(
        "unrestricted",
        "",
        "\n[schedule]\npoll_interval = \"200ms\"\n",
    );
    let database = install.database();
    let released = install.work_dir().join("released");
    // Lets the tool call go once the fire is queued, which is what the screen's own sweep does
    // while the turn holds the session.
    let releaser = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            assert!(
                Instant::now() < deadline,
                "the fire was not queued while the turn held its session"
            );
            if let Ok(connection) = rusqlite::Connection::open(&database)
                && connection
                    .query_row(
                        "SELECT count(*) FROM inbox_items WHERE schedule_id IS NOT NULL \
                         AND appended_at IS NULL",
                        [],
                        |row| row.get::<_, i64>(0),
                    )
                    .is_ok_and(|count| count > 0)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        std::fs::write(&released, "").expect("release the tool call");
    });
    let until_answered = format!("{AWAITED}SCREEN_FIRE_REPLY{AWAITED}/exit");
    let screens = run_screen(&install, HELD, &["remind me, then wait", &until_answered]);
    releaser.join().expect("the fire was queued");

    let rows = final_screen(&screens);
    let position = |what: &str, found: &dyn Fn(&String) -> bool| {
        rows.iter()
            .position(found)
            .unwrap_or_else(|| panic!("no row shows {what}: {rows:#?}"))
    };
    let called = position("the held round", &|row: &String| row.starts_with("▸ "));
    let fired = position("the fire's direction", &|row: &String| {
        row.starts_with("• Schedule ") && row.ends_with(" fired: SCREEN_FIRE_MARKER")
    });
    let replied = position("the reply", &|row: &String| {
        row.contains("SCREEN_FIRE_REPLY")
    });
    assert!(
        called < fired && fired < replied,
        "the fire is said behind the call it landed after, above the reply: {rows:#?}"
    );
    let connection = rusqlite::Connection::open(install.database()).expect("open the store");
    let fires: i64 = connection
        .query_row(
            "SELECT count(*) FROM turns WHERE source = 'schedule'",
            [],
            |row| row.get(0),
        )
        .expect("count the fires' turns");
    assert_eq!(fires, 0, "no turn of the fire's own");
}

/// Leaving while a due schedule's gate runs gives the schedule back: the gate is stopped with the
/// sweep, and the schedule is due again at the next start rather than held for `claim_lease`, with
/// no attempt counted toward parking it.
#[test]
fn leaving_while_a_gate_runs_gives_its_schedule_back() {
    let marker = marker("323");
    let install = screen_install(
        "unrestricted",
        "",
        "\n[schedule]\npoll_interval = \"200ms\"\n",
    );
    install.write_script(format!(
        r#"[
 [{{"type":"tool_use_start","id":"t1","name":"schedule_create"}},
  {{"type":"tool_use_end","input":{{"prompt":"NEVER_FIRED","every":"2s",
    "gate":{{"check":{{"command":"{marker}"}},"when":"succeeded"}}}}}},
  {{"type":"message_end","stop_reason":"tool_use"}}],
 [{{"type":"text","text":"WATCH_SET"}},
  {{"type":"message_end","stop_reason":"end_turn"}}]
]"#
    ));
    let (pid, master) = spawn_screen(&install, false);
    let until_set = format!("{AWAITED}WATCH_SET{AWAITED}{KEYS_ONLY}");
    let screens = pump(master, &["watch the deploy", &until_set], false, COLUMNS).screens;
    let database = install.database();
    let claim = || -> Option<(bool, i64)> {
        rusqlite::Connection::open(&database)
            .and_then(|connection| {
                connection.query_row(
                    "SELECT claimed_by IS NOT NULL, attempts FROM schedules",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .ok()
    };
    support::wait_until("the gate to run", Duration::from_secs(30), || {
        claim().is_some_and(|(claimed, _)| claimed) && !processes_running(&marker).is_empty()
    });
    let exit = reap(pid, Some((master, "/exit\r")));
    let survivors = processes_running(&marker);
    for survivor in &survivors {
        // SAFETY: a pid this test's own gate command marks, found just above.
        unsafe {
            libc::kill(*survivor, libc::SIGKILL);
        }
    }
    assert_eq!(exit, Some(0), "{screens:#?}");
    assert!(survivors.is_empty(), "the gate was stopped with the sweep");
    assert_eq!(
        claim(),
        Some((false, 0)),
        "the schedule is given back, and its claim not counted"
    );
}

/// A followup still held when a termination lands is not sent: the turn the termination stops
/// hands it over as it ends, while the listener waits on the background task it stopped, and the
/// host, told to leave, opens no turn for it.
#[test]
fn a_held_followup_is_not_sent_once_the_process_is_terminated() {
    const HELD_TURN: &str = r#"[
 [{"type":"tool_use_start","id":"t1","name":"shell_execute"},
  {"type":"tool_use_end","input":{"command":"sleep 60","background":true,"timeout_ms":600000}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"TURN_HELD"},
  {"type":"sleep","ms":60000},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"text","text":"FOLLOWUP_ANSWERED"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let install = screen_install(
        "unrestricted",
        "send_class = \"followup\"",
        "\n[background]\nenabled = true\n",
    );
    install.write_script(HELD_TURN);
    let mut master: RawFd = -1;
    let size = libc::winsize {
        ws_row: ROWS,
        ws_col: COLUMNS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let prepared = PreparedExec::meka(&install, &["-r"]);
    // SAFETY: as in `drive_run`.
    let pid = unsafe {
        libc::forkpty(
            &mut master,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &size as *const libc::winsize as *mut libc::winsize,
        )
    };
    assert!(pid >= 0, "forkpty failed");
    if pid == 0 {
        // SAFETY: the child of a threaded process, so only what `PreparedExec::exec` promises.
        unsafe { prepared.exec() }
    }
    keep_master_here(master);
    // The last input sends nothing: it holds the driver until the followup is shown waiting.
    let followup = format!("{AWAITED}TURN_HELD{AWAITED}HELD_FOLLOWUP_WORDS");
    let until_it_waits = format!("{AWAITED}(followup, waiting){AWAITED}{KEYS_ONLY}");
    let rows = pump(
        master,
        &["start it", &followup, &until_it_waits],
        false,
        COLUMNS,
    )
    .left;
    assert!(
        rows.iter().any(|row| row.contains("(followup, waiting)")),
        "the followup is held when the signal lands: {rows:#?}"
    );
    // SAFETY: as in `a_termination_mid_sweep_fires_no_further_schedule`.
    let exit = unsafe {
        libc::kill(pid, libc::SIGTERM);
        let mut status = 0;
        let mut written = [0u8; 65536];
        let deadline = Instant::now() + Duration::from_secs(30);
        let exit = loop {
            if libc::waitpid(pid, &mut status, libc::WNOHANG) == pid {
                break Some(if libc::WIFEXITED(status) {
                    libc::WEXITSTATUS(status)
                } else {
                    -1
                });
            }
            if Instant::now() > deadline {
                break None;
            }
            // The terminal is read while the screen leaves, as in the termination test above.
            let mut poll = libc::pollfd {
                fd: master,
                events: libc::POLLIN,
                revents: 0,
            };
            if libc::poll(&mut poll, 1, 50) > 0 && poll.revents & libc::POLLIN != 0 {
                libc::read(master, written.as_mut_ptr().cast(), written.len());
            }
        };
        libc::close(master);
        if exit.is_none() {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, &mut status, 0);
        }
        exit
    };
    assert_eq!(exit, Some(130), "the screen leaves on the signal");

    let connection = rusqlite::Connection::open(install.database()).expect("open the store");
    let turns: Vec<(String, Option<String>)> = connection
        .prepare("SELECT status, cancel_reason FROM turns ORDER BY rowid")
        .expect("prepare")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("the turns");
    assert_eq!(
        turns,
        [("canceled".to_string(), Some("server_shutdown".to_string()))],
        "the turn the signal stopped, and none opened after it"
    );
    let said: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE content LIKE '%HELD_FOLLOWUP_WORDS%'",
            [],
            |row| row.get(0),
        )
        .expect("count the messages");
    assert_eq!(said, 0, "the followup reached no conversation");
}

/// A rewind takes its turn off the screen as well as out of the conversation: the turn before it
/// stays, and one row says how many turns went, then and when the session is resumed.
#[test]
fn a_rewind_takes_its_turns_off_the_screen() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &[
        "FIRST_PROMPT",
        "SECOND_PROMPT",
        "/rewind",
        "/exit",
    ]);
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row.contains("First answer.")),
        "{rows:#?}"
    );
    assert!(
        !rows
            .iter()
            .any(|row| row.contains("SECOND_PROMPT") || row.contains("Second answer.")),
        "the rewound turn is gone: {rows:#?}"
    );
    assert!(
        rows.iter().any(|row| row == "• Rewound 1 turn"),
        "{rows:#?}"
    );
    let resumed = run_screen(&install, TWO_TURNS, &["/exit"]);
    let rows = final_screen(&resumed);
    assert!(
        rows.iter().any(|row| row.contains("First answer."))
            && rows.iter().any(|row| row == "• Rewound 1 turn")
            && !rows.iter().any(|row| row.contains("Second answer.")),
        "a resume shows what the rewind left: {rows:#?}"
    );
}

/// A refused command answers in a panel, quoting the value as a value, and the panel leaves no
/// row behind once Esc closes it.
#[test]
fn a_rewind_with_a_bad_count_is_refused_in_a_panel() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &["/rewind all", "\x1b", "/exit"]);
    let open = &screens[1];
    assert!(
        open.iter()
            .any(|row| row == "  /rewind takes a turn count of 1 or more, not 'all'"),
        "the refusal is the panel's body: {open:#?}"
    );
    assert_eq!(open.last().map(String::as_str), Some("  Esc to close"));
    let rows = final_screen(&screens);
    assert!(
        !rows
            .iter()
            .any(|row| row.contains("/rewind takes") || row.contains("Rewound")),
        "nothing stays on the transcript, and nothing was rewound: {rows:#?}"
    );
}

/// What a command says back that is not a fact of the session is a panel, not a row: `/export`
/// before any turn has nothing to export, and says so until Esc.
#[test]
fn a_command_s_refusal_is_a_panel_that_leaves_no_row() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &["/export", "\x1b", "/exit"]);
    let open = &screens[1];
    assert!(
        open.iter()
            .any(|row| row == "  No active session to export"),
        "the refusal is the panel's body: {open:#?}"
    );
    assert_eq!(open.last().map(String::as_str), Some("  Esc to close"));
    let rows = final_screen(&screens);
    assert!(
        !rows.iter().any(|row| row.contains("No active session")),
        "nothing stays on the transcript: {rows:#?}"
    );
}

/// `/memory` is a picker of the saved memories by name and description, and Enter shows the
/// picked one in full.
#[test]
fn the_memory_picker_shows_the_picked_memory() {
    const SAVES_A_MEMORY: &str = r#"[
 [{"type":"tool_use_start","id":"t1","name":"memory_write"},
  {"type":"tool_use_end","input":{"name":"ramen-protocol","description":"What to do when the ramen runs out","body":"Buy more."}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"Saved."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, SAVES_A_MEMORY, &[
        "remember", "/memory", "\r", "\x1b", "/exit",
    ]);
    let picker = &screens[2];
    assert!(
        picker
            .iter()
            .any(|row| row == "  ramen-protocol  What to do when the ramen runs out"),
        "the picker lists the memory by name and description: {picker:#?}"
    );
    let shown = &screens[3];
    assert!(
        shown.iter().any(|row| row.contains("Buy more.")),
        "Enter shows the picked memory in full: {shown:#?}"
    );
}

/// A turn that fails mid-answer keeps what streamed on screen, with the failure under it.
#[test]
fn a_failed_turn_shows_its_partial_answer_in_its_own_turn() {
    const FAILS_MID_ANSWER: &str = r#"[
 [{"type":"text","text":"partial answer before the failure"},
  {"type":"fail","message":"provider exploded"}],
 [{"type":"text","text":"recovered"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, FAILS_MID_ANSWER, &["first", "second", "/exit"]);
    let rows = final_screen(&screens);
    let partial = rows
        .iter()
        .position(|row| row.contains("partial answer before the failure"))
        .unwrap_or_else(|| panic!("what streamed stays: {rows:#?}"));
    // The failure in the words its record keeps, the provider's own under them.
    let error = rows
        .iter()
        .position(|row| row.starts_with("■ "))
        .filter(|at| {
            rows.get(at + 1)
                .is_some_and(|row| row.contains("provider exploded"))
        })
        .unwrap_or_else(|| panic!("the failure is said: {rows:#?}"));
    let recovered = rows
        .iter()
        .position(|row| row == "  recovered")
        .unwrap_or_else(|| panic!("the next turn answers: {rows:#?}"));
    assert!(
        partial < error && error < recovered,
        "the failure sits under its turn and ahead of the next: {rows:#?}"
    );
}

/// A thought shows open while it streams and folds to its row once the answer starts; with
/// `[display].expand_streaming_thinking = false` it streams as its row alone.
#[test]
fn a_streaming_thought_shows_open_until_the_answer_starts() {
    const THOUGHT: &str = r#"[
 [{"type":"thinking_delta","text":"Reading the stylesheet first.\n\nThen the footer."},
  {"type":"sleep","ms":4000},
  {"type":"thinking_delta","text":"\n\nBoth use margin-top."},
  {"type":"thinking_complete"},
  {"type":"text","text":"Fixed both."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    // The first Ctrl+L is the capture while the thought streams.
    let redraw = format!("{INTO_THE_TURN}\x0c");
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, THOUGHT, &[
        "fix the spacing",
        &redraw,
        "\x0c",
        "\x0c",
        "/exit",
    ]);
    let streaming = &screens[1];
    assert!(
        streaming.iter().any(|row| row == "• Thinking")
            && streaming
                .iter()
                .any(|row| row == "  Reading the stylesheet first.")
            && streaming.iter().any(|row| row == "  Then the footer."),
        "open while it streams: {streaming:#?}"
    );
    let rows = final_screen(&screens);
    assert!(
        rows.iter()
            .any(|row| row.starts_with("• Thinking · Reading the stylesheet first."))
            && !rows.iter().any(|row| row == "  Then the footer."),
        "folded to its row once the answer started: {rows:#?}"
    );
    assert!(rows.iter().any(|row| row == "  Fixed both."), "{rows:#?}");

    let install = screen_install("read", "expand_streaming_thinking = false", "");
    let screens = run_screen(&install, THOUGHT, &[
        "fix the spacing",
        &redraw,
        "\x0c",
        "\x0c",
        "/exit",
    ]);
    let streaming = &screens[1];
    assert!(
        streaming
            .iter()
            .any(|row| row == "• Thinking · Then the footer.")
            && !streaming.iter().any(|row| row == "  Then the footer."),
        "off, it streams as its row: {streaming:#?}"
    );
}

/// A block lit under the mouse goes dark once the mouse has rested, and when the terminal says it
/// lost focus: a terminal never says the mouse left, so the last place it reported is not kept.
/// The screen asks for focus reports to hear the second, and gives them back when it leaves.
#[test]
fn a_block_s_light_goes_out_when_the_mouse_rests_or_the_focus_goes() {
    const THOUGHT: &str = r#"[
 [{"type":"thinking_delta","text":"Reading the stylesheet first."},
  {"type":"thinking_complete"},
  {"type":"text","text":"Fixed both."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    // The thinking row is the fifth of the screen: the prompt's three rows and a blank above it.
    const THINKING_ROW: u16 = 4;
    const LIT: vt100::Color = vt100::Color::Rgb(255, 255, 255);
    let onto_the_row = format!("\x1b[<35;10;{}M", THINKING_ROW + 1);
    let moved = format!("{onto_the_row}{KEYS_ONLY}");
    let moved_then_focus_lost = format!("{onto_the_row}\x1b[O{KEYS_ONLY}");
    let install = screen_install("read", "", "");
    install.write_script(THOUGHT);
    // Each `\x0c` is sent a quiet spell after the input before it, so the screen read after two
    // of them is the one a rested pointer has left, however slowly the suite runs. The focus
    // goes in the same write as the move, so the screen after it is read before a rest would
    // have put the light out anyway.
    let run = drive_run(
        &install,
        &[
            "fix the spacing",
            &moved,
            "\x0c",
            "\x0c",
            &moved_then_focus_lost,
            "/exit",
        ],
        false,
    );
    for screen in [4, 5] {
        assert!(
            run.screens[screen][usize::from(THINKING_ROW)].starts_with("• Thinking · Reading"),
            "the thinking row is where the pointer was sent: {:#?}",
            run.screens[screen]
        );
    }
    // The row's glyph is its first cell, white while the row is lit.
    let glyph_color = |screen: usize| {
        run.terminals[screen]
            .cell(THINKING_ROW, 0)
            .expect("a cell of the screen")
            .fgcolor()
    };
    assert_ne!(glyph_color(4), LIT, "a pointer at rest lights nothing");
    assert_ne!(glyph_color(5), LIT, "nor does one the focus left with");
    let last = |mode: &[u8]| {
        run.output
            .windows(mode.len())
            .rposition(|window| window == mode)
    };
    let asked = last(b"\x1b[?1004h").expect("the screen asks for focus reports");
    assert!(
        last(b"\x1b[?1004l").is_some_and(|given_back| given_back > asked),
        "and gives them back when it leaves"
    );
}

/// A click in the composer puts the cursor where it landed: on a cell of the text, and from the
/// block's padding and gutter on the nearest cell of it. While the recall search stands in the
/// text's place there is no text to click in, and the cursor stays where it was.
#[test]
fn a_click_in_the_composer_puts_the_cursor_there() {
    // The first of the composer's two rows of text, counted from 1 as a mouse report counts: the
    // status row is the screen's last, and a row of padding stands between it and the text.
    const FIRST_ROW: u16 = ROWS - 3;
    let text_rows = |screen: &[String]| -> Vec<String> {
        screen
            .iter()
            .skip(usize::from(FIRST_ROW) - 1)
            .take(2)
            .cloned()
            .collect()
    };
    let click = |column: u16, row: u16| {
        format!("\x1b[<0;{column};{row}M\x1b[<0;{column};{row}m{KEYS_ONLY}")
    };
    let keys = |keys: &str| format!("{keys}{KEYS_ONLY}");
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, "[]", &[
        // Alt+Enter between the two lines.
        &keys("hello world\x1b\rsecond"),
        // On the `w`.
        &click(9, FIRST_ROW),
        &keys("X"),
        // The padding row above the text, in the gutter.
        &click(1, FIRST_ROW - 1),
        &keys("Y"),
        // Ctrl+R: the search takes the text's place, and Esc gives it back.
        "\x12",
        &click(9, FIRST_ROW),
        "\x1b",
        &keys("Z"),
        "\x03",
        "/exit",
    ]);
    assert_eq!(
        text_rows(&screens[1]),
        ["▎ hello world", "▎ second"],
        "the text is on the rows the clicks are sent to: {:#?}",
        screens[1]
    );
    assert_eq!(text_rows(&screens[3]), ["▎ hello Xworld", "▎ second"]);
    assert_eq!(
        text_rows(&screens[5]),
        ["▎ Yhello Xworld", "▎ second"],
        "from the padding and the gutter, the nearest cell"
    );
    assert_eq!(
        text_rows(&screens[9]),
        ["▎ YZhello Xworld", "▎ second"],
        "a click on the search moved nothing"
    );
}

/// A composer holding more rows than it shows marks where its view stands with a thumb in its
/// right margin, and the wheel over it scrolls its text.
#[test]
fn a_tall_composer_shows_a_scroll_thumb_and_takes_the_wheel() {
    // A third of the screen is the composer's at most: thirteen rows of forty, eleven of them
    // text between the two rows of padding. The status row is the screen's last.
    const TEXT_ROWS: usize = 11;
    const LAST_TEXT_ROW: usize = ROWS as usize - 3;
    let text_rows = |screen: &[String]| -> Vec<String> {
        screen
            .iter()
            .skip(LAST_TEXT_ROW + 1 - TEXT_ROWS)
            .take(TEXT_ROWS)
            .cloned()
            .collect()
    };
    // Each row's words, and whether the thumb stands in its margin.
    let read = |row: &str| -> (String, bool) {
        let words = row.trim_end_matches('▐').trim_end().to_string();
        (words, row.ends_with('▐'))
    };
    // Fourteen lines, Alt+Enter between them.
    let lines = (0..14)
        .map(|line| format!("l{line}"))
        .collect::<Vec<_>>()
        .join("\x1b\r");
    let wheel_up = format!("\x1b[<64;10;{LAST_TEXT_ROW}M");
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, "[]", &[
        &format!("{lines}{KEYS_ONLY}"),
        &format!("{}{KEYS_ONLY}", wheel_up.repeat(3)),
        "\x03",
        "/exit",
    ]);
    let typed: Vec<(String, bool)> = text_rows(&screens[1]).iter().map(|row| read(row)).collect();
    assert_eq!(
        (typed[0].clone(), typed[TEXT_ROWS - 1].clone()),
        (("▎ l3".to_string(), false), ("▎ l13".to_string(), true)),
        "the end shows, and the thumb stands at the bottom, off the top: {:#?}",
        screens[1]
    );
    let scrolled: Vec<(String, bool)> =
        text_rows(&screens[2]).iter().map(|row| read(row)).collect();
    assert_eq!(
        (scrolled[0].clone(), scrolled[TEXT_ROWS - 1].clone()),
        (("▎ l0".to_string(), true), ("▎ l10".to_string(), false)),
        "three turns of the wheel brought the start, and the thumb with it: {:#?}",
        screens[2]
    );
}

/// A thought that ends while the view is scrolled up stays open under the reader, and folds once
/// the view is back at the bottom.
#[test]
fn a_streaming_thought_waits_to_fold_while_the_view_is_scrolled_up() {
    let thought: String = (1..=30)
        .map(|n| format!("line {n} of the reasoning\\n\\n"))
        .collect();
    let script = format!(
        r#"[[{{"type":"thinking_delta","text":"{thought}"}},{{"type":"sleep","ms":4000}},
            {{"type":"thinking_complete"}},{{"type":"text","text":"The answer."}},
            {{"type":"message_end","stop_reason":"end_turn"}}]]"#
    );
    let install = screen_install("read", "", "");
    // Up while the thought streams; the captures after it wait for the turn's end.
    let wheel_up = format!("{INTO_THE_TURN}\x1b[<64;10;10M");
    let screens = run_screen(&install, &script, &[
        "think", &wheel_up, "\x0c", "\x0c", "\x0c", "\x1b", "/exit",
    ]);
    let held = &screens[5];
    assert!(
        !held.iter().any(|row| row.contains("Esc to stop"))
            && held.iter().any(|row| row.contains("↓ back to bottom")),
        "the turn has ended with the view scrolled up: {held:#?}"
    );
    assert!(
        held.iter().any(|row| row == "  line 20 of the reasoning"),
        "the thought stays open under the reader: {held:#?}"
    );
    let rows = final_screen(&screens);
    assert!(
        rows.iter()
            .any(|row| row.starts_with("• Thinking · line 1 of the reasoning"))
            && !rows.iter().any(|row| row == "  line 20 of the reasoning"),
        "back at the bottom, it folds: {rows:#?}"
    );
}

/// A session that recorded reasoning shows it again on resume, rendered rather than as source,
/// when the config asks for the whole block.
#[test]
fn a_resumed_session_replays_the_reasoning_it_recorded() {
    const REASONED: &str = r#"[
 [{"type":"thinking_delta","text":"**Weighing it** then deciding."},
  {"type":"thinking_complete"},
  {"type":"text","text":"Here is the answer."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let install = screen_install("read", "", "");
    let first = run_screen(&install, REASONED, &["think about it", "/exit"]);
    let rows = final_screen(&first);
    assert!(
        rows.iter()
            .any(|row| row.contains("Weighing it then deciding")),
        "the live turn has to render it before a replay can repeat it: {rows:#?}"
    );
    let resumed = run_screen(&install, REASONED, &["/exit"]);
    let rows = final_screen(&resumed);
    assert!(
        rows.iter()
            .any(|row| row.contains("Weighing it then deciding")),
        "the resumed session dropped the reasoning it recorded: {rows:#?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.starts_with("• Finished ") && row.contains(" after ")),
        "the recorded turn closes on the replay as it did live: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains("**")),
        "and shows it rendered, not as source: {rows:#?}"
    );
    assert!(
        !rows
            .iter()
            .any(|row| row.starts_with("• Resuming session ")),
        "a resume is not announced unless asked for: {rows:#?}"
    );
}

/// A run of tool calls the agent says something after folds into one row that says what it did,
/// on the live screen and on a resume of the session alike.
#[test]
fn a_finished_run_of_calls_folds_into_one_row() {
    const SCRIPT: &str = r#"[
 [{"type":"tool_use_start","id":"t1","name":"checklist_read"},
  {"type":"tool_use_end","input":{}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"tool_use_start","id":"t2","name":"checklist_read"},
  {"type":"tool_use_end","input":{}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"Nothing is open."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let install = screen_install("read", "", "");
    let live = run_screen(&install, SCRIPT, &["check the list", "/exit"]);
    let resumed = drive(&install, &["/exit"]);
    for rows in [final_screen(&live), final_screen(&resumed)] {
        assert!(
            rows.iter().any(|row| row == "▸ Used 2 tools")
                && !rows.iter().any(|row| row.starts_with("• checklist_read")),
            "the run is one row: {rows:#?}"
        );
        assert!(
            rows.iter().any(|row| row == "  Nothing is open."),
            "the words after it stand: {rows:#?}"
        );
    }
}

/// A resumed session holds the checklist it was left with: the item's id is the one the next
/// edit lands on.
#[test]
fn a_resumed_session_holds_the_checklist_it_was_left_with() {
    const FIRST: &str = r#"[
 [{"type":"tool_use_start","id":"t1","name":"checklist_add"},
  {"type":"tool_use_end","input":{"items":["ask Sam"]}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"tool_use_start","id":"t2","name":"checklist_edit"},
  {"type":"tool_use_end","input":{"id":1,"status":"deferred","reason":"waiting on Sam"}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"Waiting."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    const SECOND: &str = r#"[
 [{"type":"tool_use_start","id":"t3","name":"checklist_edit"},
  {"type":"tool_use_end","input":{"id":1,"status":"in_progress"}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"On it."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    // Unfolded, so the list each call left stays on the screen to be read.
    let install = screen_install("read", "fold_steps = false", "");
    let first = run_screen(&install, FIRST, &["plan it", "/exit"]);
    let rows = final_screen(&first);
    let row = rows
        .iter()
        .position(|row| row.contains("» ask Sam (waiting on Sam)"))
        .unwrap_or_else(|| panic!("{rows:#?}"));
    assert!(
        rows[row + 1].is_empty(),
        "the row says the item is parked and nothing sits under it: {rows:#?}"
    );
    let resumed = run_screen(&install, SECOND, &["carry on", "/exit"]);
    let rows = final_screen(&resumed);
    assert!(
        rows.iter().any(|row| row.contains("› ask Sam")),
        "the edit landed on the recovered id: {rows:#?}"
    );
}

/// The nudge is a stage direction on the transcript, set off on both sides like a tool call: the
/// model's reply above it, the next round below it, and a blank line between it and each.
#[test]
fn a_nudge_is_a_stage_direction_set_off_from_the_reply_and_the_next_round() {
    const SCRIPT: &str = r#"[
 [{"type":"tool_use_start","id":"t1","name":"checklist_add"},
  {"type":"tool_use_end","input":{"items":["write the tests"]}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"I have planned it."},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"tool_use_start","id":"t2","name":"checklist_edit"},
  {"type":"tool_use_end","input":{"id":1,"status":"completed"}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"Done."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, SCRIPT, &["plan and do it", "/exit"]);
    let rows = final_screen(&screens);
    let at = rows
        .iter()
        .position(|row| row == "• Checklist: 1 open item, continuing, nudge 1 of 3")
        .unwrap_or_else(|| panic!("the nudge is a row of its own: {rows:#?}"));
    assert_set_off_by_one_blank(rows, at, at, "the nudge");
    assert!(
        rows[..at]
            .iter()
            .any(|row| row.contains("I have planned it.")),
        "the reply it annotates is above it: {rows:#?}"
    );
    assert!(
        rows[at..].iter().any(|row| row == "  Done."),
        "and the round it opens is below it: {rows:#?}"
    );
}

/// The whole arc on the screen, through its watcher: an item deferred on a running task lets the
/// turn end, the task's end wakes the screen, the report is a turn of its own, and that turn is
/// held by the item until the model disposes of it, with the stage direction saying so between
/// the model's note and the round that does.
///
/// The task is played by a thread on the store, because the script cannot name an id the real
/// tool would make up: recorded running once the session exists, and ended once the deferral is
/// on the record, so its end lands inside the deferring turn, the window the report has to wait
/// out.
#[test]
fn an_outcome_turn_is_held_by_the_item_deferred_on_its_task() {
    const TASK: &str = "1a2b3c4d-0000-4000-8000-000000000000";
    const SCRIPT: &str = r#"[
 [{"type":"tool_use_start","id":"t1","name":"checklist_add"},
  {"type":"tool_use_end","input":{"items":["read the build log"]}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"sleep","ms":600},
  {"type":"tool_use_start","id":"t2","name":"checklist_edit"},
  {"type":"tool_use_end","input":{"id":1,"status":"deferred","reason":"building","task":"1a2b3c4d"}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"Build started."},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"text","text":"Noted."},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"tool_use_start","id":"t3","name":"checklist_edit"},
  {"type":"tool_use_end","input":{"id":1,"status":"completed"}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"Read it."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let install = screen_install(
        "read",
        "",
        "\n[background]\nenabled = true\n\n[schedule]\npoll_interval = \"200ms\"\n",
    );
    let database = install.database();
    let player = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(60);
        let (connection, session_id) = loop {
            assert!(Instant::now() < deadline, "the session never appeared");
            if let Ok(connection) = rusqlite::Connection::open(&database)
                && let Ok(id) = connection.query_row("SELECT id FROM sessions LIMIT 1", [], |row| {
                    row.get::<_, String>(0)
                })
            {
                break (connection, id);
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        connection
            .execute(
                "INSERT INTO background_tasks (id, session_id, tool, label, status, started_at) \
                 VALUES (?1, ?2, 'shell_execute', 'make', 'running', ?3)",
                rusqlite::params![TASK, session_id, chrono::Utc::now().to_rfc3339()],
            )
            .expect("a running task");
        loop {
            assert!(Instant::now() < deadline, "the deferral never landed");
            let deferred: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE content LIKE '%Item 1 is deferred%'",
                    [],
                    |row| row.get(0),
                )
                .expect("count");
            if deferred > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        connection
            .execute(
                "UPDATE background_tasks SET status = 'completed', outcome = ?3, \
                 finished_at = ?2 WHERE id = ?1",
                rusqlite::params![TASK, chrono::Utc::now().to_rfc3339(), "ok\n"],
            )
            .expect("the task ends");
    });
    // The pause in the second round is where the thread records the task; it has to stay under
    // the driver's quiet window, or the driver reads the silence as idle and types the exit.
    let screens = run_screen(&install, SCRIPT, &["build and read", "/exit"]);
    player.join().expect("the task was played");

    let rows = final_screen(&screens);
    let body = &rows[rows
        .iter()
        .position(|row| row == "▎ build and read")
        .unwrap_or_else(|| panic!("the prompt: {rows:#?}"))..];
    let position = |needle: &str| {
        body.iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("no row contains {needle:?}: {body:#?}"))
    };
    let started = position("Build started.");
    let report = position("• Background task 1a2b3c4d finished after ");
    let noted = position("Noted.");
    let nudge = position("• Checklist: 1 open item, continuing, nudge 1 of 3");
    let read = position("Read it.");
    assert!(
        started < report && report < noted && noted < nudge && nudge < read,
        "the deferring turn ends, the report opens a turn, and the nudge holds it: {body:#?}"
    );
    assert_eq!(
        body.iter()
            .filter(|row| row.contains("continuing, nudge"))
            .count(),
        1,
        "the deferring turn itself was not nudged: {body:#?}"
    );
    // The direction ends with how long the task ran: nothing of its output follows.
    assert!(
        body[report]
            .split("finished after ")
            .nth(1)
            .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_alphanumeric() || c == ' ')),
        "{body:#?}"
    );
    assert!(
        !body
            .iter()
            .any(|row| row.contains("[Background task reporting")
                || row.trim_start().trim_start_matches("> ") == "ok"),
        "the prompt and the output stay with the model: {body:#?}"
    );
    assert_set_off_by_one_blank(body, report, report, "the report's direction");
}

/// A message typed while a turn runs goes to the inbox as a steer: shown at once as waiting, and
/// read by the loop at the turn's next round, after which the screen says so.
#[test]
fn a_message_typed_during_a_turn_is_a_steer_the_turn_reads() {
    const SLOW: &str = r#"[
 [{"type":"text","text":"Starting."},
  {"type":"sleep","ms":2000},
  {"type":"tool_use_start","id":"t1","name":"schedule_list"},
  {"type":"tool_use_end","input":{}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"Done after the steer."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let install = screen_install("read", "", "");
    let steer = format!("{INTO_THE_TURN}also check the logs");
    let screens = run_screen(&install, SLOW, &["go", &steer, "/exit"]);
    let typed = &screens[2];
    assert!(
        typed.iter().any(|row| row == "▎ also check the logs"),
        "the steer is on screen the moment it is typed: {typed:#?}"
    );
    let rows = final_screen(&screens);
    let steer = rows
        .iter()
        .position(|row| row == "▎ (steer)")
        .unwrap_or_else(|| panic!("the steer is marked read once the loop took it: {rows:#?}"));
    let done = rows
        .iter()
        .position(|row| row == "  Done after the steer.")
        .unwrap_or_else(|| panic!("the turn went on: {rows:#?}"));
    assert!(steer < done, "{rows:#?}");
    assert!(
        !rows.iter().any(|row| row.contains("waiting")),
        "nothing is left waiting once the turn has read it: {rows:#?}"
    );
}

/// An item waiting for the session on screen while it is idle opens a turn: the item is drawn as
/// the prompt it is, and the reply under it.
#[test]
fn an_item_waiting_for_the_idle_session_on_screen_opens_a_turn() {
    let install = screen_install("read", "", "\n[schedule]\npoll_interval = \"200ms\"\n");
    let session = seed_session(&install, &install.work_dir(), "seed");
    support::plant_inbox_item(
        &install.database(),
        &session,
        "followup",
        "SCREEN_INBOX_WORDS",
    );
    install.write_script(
        r#"[
 [{"type":"text","text":"SCREEN_INBOX_REPLY"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#,
    );
    let until_answered = format!("{AWAITED}SCREEN_INBOX_REPLY{AWAITED}/exit");
    let screens = drive(&install, &[&until_answered]);
    let rows = final_screen(&screens);
    let position = |needle: &str| {
        rows.iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("no row contains {needle:?}: {rows:#?}"))
    };
    assert!(
        position("SCREEN_INBOX_WORDS") < position("SCREEN_INBOX_REPLY"),
        "{rows:#?}"
    );
}

/// Once a turn that carries `carried` has opened, plant a followup saying `words` for its session,
/// then write `planted` in the work directory, which the first round of the tests' scripts waits
/// for: the item lands after the turn's opening has read the inbox and before its last pause.
/// Answers the item's id.
fn plant_a_followup_while_it_runs(
    install: &Install,
    carried: &str,
    words: &str,
) -> std::thread::JoinHandle<String> {
    let database = install.database();
    let planted = install.work_dir().join("planted");
    let carried = format!("%{carried}%");
    let words = words.to_string();
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(60);
        let session_id = loop {
            assert!(Instant::now() < deadline, "the turn never opened");
            if let Ok(connection) = rusqlite::Connection::open(&database)
                && let Ok(id) = connection.query_row(
                    "SELECT session_id FROM messages WHERE content LIKE ?1",
                    [&carried],
                    |row| row.get::<_, String>(0),
                )
            {
                break id;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let item = support::plant_inbox_item(&database, &session_id, "followup", &words);
        std::fs::write(&planted, "").expect("the signal");
        item
    })
}

/// A followup left waiting when a typed turn ends, since a turn's pauses read steers alone, opens a
/// turn as that turn ends, before the screen is handed back: the watcher's ticker, an hour here,
/// has no part in it.
#[test]
fn a_followup_left_by_a_typed_turn_opens_a_turn_as_it_ends() {
    let install = screen_install("unrestricted", "", "\n[schedule]\npoll_interval = \"1h\"\n");
    assert_a_followup_left_by_the_turn_opens_one(&install, "TYPED_PROMPT", "TYPED_PROMPT");
}

/// The same after a turn a command opened, a skill's here.
#[test]
fn a_followup_left_by_a_skill_s_turn_opens_a_turn_as_it_ends() {
    let install = screen_install("unrestricted", "", "\n[schedule]\npoll_interval = \"1h\"\n");
    let skill = install.config_dir().join("skills").join("waiting");
    std::fs::create_dir_all(&skill).expect("skill dir");
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: waiting\ndescription: Waits\n---\nSKILL_BODY_WORDS\n",
    )
    .expect("seed the skill");
    assert_a_followup_left_by_the_turn_opens_one(&install, "/skill waiting", "SKILL_BODY_WORDS");
}

/// Send `opening`, whose turn carries `carried`, plant a followup while that turn runs, and see a
/// turn opened on the followup the moment it ends.
fn assert_a_followup_left_by_the_turn_opens_one(install: &Install, opening: &str, carried: &str) {
    const SCRIPT: &str = r#"[
 [{"type":"tool_use_start","id":"t1","name":"shell_execute"},
  {"type":"tool_use_end","input":{"command":"while [ ! -e planted ]; do sleep 0.05; done"}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"FIRST_REPLY"},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"text","text":"FOLLOWUP_REPLY"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let player = plant_a_followup_while_it_runs(install, carried, "FOLLOWUP_WORDS");
    let until_answered = format!("{AWAITED}FOLLOWUP_REPLY{AWAITED}/exit");
    let screens = run_screen(install, SCRIPT, &[opening, &until_answered]);
    let item = player.join().expect("the item was planted");

    let rows = final_screen(&screens);
    let position = |needle: &str| {
        rows.iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("no row contains {needle:?}: {rows:#?}"))
    };
    assert!(
        position("FIRST_REPLY") < position("FOLLOWUP_WORDS")
            && position("FOLLOWUP_WORDS") < position("FOLLOWUP_REPLY"),
        "{rows:#?}"
    );
    let connection = rusqlite::Connection::open(install.database()).expect("open the store");
    let sources: Vec<String> = connection
        .prepare("SELECT source FROM turns ORDER BY rowid")
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("the turns");
    assert_eq!(sources, ["client", "inbox"], "{rows:#?}");
    let delivered: Option<String> = connection
        .query_row(
            "SELECT delivered_at FROM inbox_items WHERE id = ?1",
            [&item],
            |row| row.get(0),
        )
        .expect("the item");
    assert!(delivered.is_some(), "the second turn delivered the item");
}

/// The screen says what the driver decided when an inbox turn fails: an item whose turn failed in a
/// way waiting can change is tried again, at a time it names, and one no retry would help is given
/// up on, with the reason. Each is said once: the driver's own log of it is not a second row.
#[test]
fn the_screen_says_when_an_item_waits_for_another_try_and_when_it_is_given_up() {
    let install = screen_install("read", "", "\n[schedule]\npoll_interval = \"200ms\"\n");
    let session = seed_session(&install, &install.work_dir(), "seed");
    let database = install.database();
    let first = support::plant_inbox_item(&database, &session, "followup", "FIRST_WORDS");
    install.write_script(
        r#"[
 [{"type":"fail_exhausted","message":"insufficient_quota","resets_after_secs":3600}],
 [{"type":"fail","message":"401 authentication_error"}]
]"#,
    );
    // The second item waits for the first's deferral, so the two turns take the rounds in order.
    let player = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            assert!(
                Instant::now() < deadline,
                "the first item was never deferred"
            );
            let attempts: u32 = rusqlite::Connection::open(&database)
                .and_then(|connection| {
                    connection.query_row(
                        "SELECT attempts FROM inbox_items WHERE id = ?1",
                        [&first],
                        |row| row.get(0),
                    )
                })
                .unwrap_or(0);
            if attempts > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        support::plant_inbox_item(&database, &session, "followup", "SECOND_WORDS");
    });
    let until_given_up = format!("{AWAITED}Gave up on a message{AWAITED}/exit");
    let screens = drive(&install, &[&until_given_up]);
    player.join().expect("the second item was planted");

    let rows = final_screen(&screens);
    let position = |needle: &str| {
        rows.iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("no row contains {needle:?}: {rows:#?}"))
    };
    assert!(
        position("• Trying the message again at ") < position("! Gave up on a message: "),
        "{rows:#?}"
    );
    let logged: Vec<&String> = rows
        .iter()
        .filter(|row| {
            row.contains("nbox turn on session") || row.contains("iving up on inbox item")
        })
        .collect();
    assert!(logged.is_empty(), "{rows:#?}");
}

/// Leaving while a typed turn runs opens no turn on what waits in the inbox: the leave stops the
/// turn first and is read only once the turn is over, so a turn opened in between would run with
/// nothing left to show or stop it.
#[test]
fn leaving_during_a_typed_turn_opens_no_turn_on_what_waits() {
    const SCRIPT: &str = r#"[
 [{"type":"tool_use_start","id":"t1","name":"shell_execute"},
  {"type":"tool_use_end","input":{"command":"while [ ! -e planted ]; do sleep 0.05; done"}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"TYPED_RUNNING"},
  {"type":"sleep","ms":60000},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"text","text":"NEVER_ANSWERED"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let install = screen_install("unrestricted", "", "\n[schedule]\npoll_interval = \"1h\"\n");
    install.write_script(SCRIPT);
    let player = plant_a_followup_while_it_runs(&install, "TYPED_PROMPT", "FOLLOWUP_WORDS");
    let until_running = format!("{AWAITED}TYPED_RUNNING{AWAITED}/exit");
    let run = drive_run(&install, &["TYPED_PROMPT", &until_running], false);
    let item = player.join().expect("the item was planted");
    assert_eq!(run.exit, Some(0), "{:#?}", run.screens);
    assert_turns_left_the_item_unread(&install, &["client"], &item, &run);
}

/// Leaving while an inbox turn runs opens no further one on what arrived meanwhile: a stop ends the
/// drain as well as the turn.
#[test]
fn leaving_during_an_inbox_turn_opens_no_turn_on_what_arrived_meanwhile() {
    const SCRIPT: &str = r#"[
 [{"type":"tool_use_start","id":"t1","name":"shell_execute"},
  {"type":"tool_use_end","input":{"command":"while [ ! -e planted ]; do sleep 0.05; done"}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"FIRST_RUNNING"},
  {"type":"sleep","ms":60000},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"text","text":"NEVER_ANSWERED"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let install = screen_install(
        "unrestricted",
        "",
        "\n[schedule]\npoll_interval = \"200ms\"\n",
    );
    let session = seed_session(&install, &install.work_dir(), "seed");
    support::plant_inbox_item(&install.database(), &session, "followup", "FIRST_WORDS");
    install.write_script(SCRIPT);
    let player = plant_a_followup_while_it_runs(&install, "FIRST_WORDS", "SECOND_WORDS");
    let until_running = format!("{AWAITED}FIRST_RUNNING{AWAITED}/exit");
    let run = drive_run(&install, &[&until_running], false);
    let item = player.join().expect("the item was planted");
    assert_eq!(run.exit, Some(0), "{:#?}", run.screens);
    assert_turns_left_the_item_unread(&install, &["client", "inbox"], &item, &run);
}

/// Leaving while an inbox turn runs opens no turn on a background outcome that became ready
/// meanwhile: the stop ends what the wake that opened the drain would do next.
#[test]
fn leaving_during_an_inbox_turn_opens_no_turn_on_an_outcome_ready_meanwhile() {
    const SCRIPT: &str = r#"[
 [{"type":"text","text":"FIRST_RUNNING"},
  {"type":"sleep","ms":60000},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"text","text":"NEVER_ANSWERED"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let install = screen_install(
        "unrestricted",
        "",
        "\n[background]\nenabled = true\n\n[schedule]\npoll_interval = \"200ms\"\n",
    );
    let session = seed_session(&install, &install.work_dir(), "seed");
    support::plant_inbox_item(&install.database(), &session, "followup", "FIRST_WORDS");
    install.write_script(SCRIPT);
    let (pid, master) = spawn_screen(&install, false);
    let until_running = format!("{AWAITED}FIRST_RUNNING{AWAITED}{KEYS_ONLY}");
    let screens = pump(master, &[&until_running], false, COLUMNS).screens;
    // Ready once the drain's turn is past the last pause that would have read it.
    let connection = rusqlite::Connection::open(install.database()).expect("open the store");
    connection
        .execute(
            "INSERT INTO background_tasks \
             (id, session_id, tool, label, status, outcome, started_at, finished_at) \
             VALUES ('7f3a1c22-0000-4000-8000-000000000000', ?1, 'shell_execute', 'make', \
             'completed', 'ok', ?2, ?2)",
            rusqlite::params![session, chrono::Utc::now().to_rfc3339()],
        )
        .expect("a finished task");
    let exit = reap(pid, Some((master, "/exit\r")));
    assert_eq!(exit, Some(0), "{screens:#?}");
    let sources: Vec<String> = connection
        .prepare("SELECT source FROM turns ORDER BY rowid")
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("the turns");
    assert_eq!(sources, ["client", "inbox"], "{screens:#?}");
}

/// The turns the store holds are `sources`, by who opened them, and `item` never reached a
/// conversation.
fn assert_turns_left_the_item_unread(install: &Install, sources: &[&str], item: &str, run: &Run) {
    let connection = rusqlite::Connection::open(install.database()).expect("open the store");
    let recorded: Vec<String> = connection
        .prepare("SELECT source FROM turns ORDER BY rowid")
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("the turns");
    assert_eq!(recorded, sources, "{:#?}", run.screens);
    let appended: Option<String> = connection
        .query_row(
            "SELECT appended_at FROM inbox_items WHERE id = ?1",
            [item],
            |row| row.get(0),
        )
        .expect("the item");
    assert_eq!(
        appended, None,
        "the item reached a turn: {:#?}",
        run.screens
    );
}

/// A turn that would run for twenty seconds, for the tests that act on it from the keyboard.
const LONG_TURN: &str = r#"[
 [{"type":"text","text":"Starting."},
  {"type":"sleep","ms":20000},
  {"type":"text","text":" Never shown."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;

/// Esc while the agent works stops the turn, the way the first Ctrl+C does.
#[test]
fn esc_stops_the_turn() {
    let install = screen_install("read", "", "");
    let stop = format!("{INTO_THE_TURN}\x1b");
    let screens = run_screen(&install, LONG_TURN, &["go", &stop, "/exit"]);
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row == "! Interrupted"),
        "the turn was stopped: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains("Never shown")),
        "nothing past the stop reached the screen: {rows:#?}"
    );
}

/// Leaving while the agent works stops the turn first, so the process is gone at once rather than
/// working on headless until the turn ends by itself.
#[test]
fn leaving_during_a_turn_stops_it() {
    let install = screen_install("read", "", "");
    install.write_script(LONG_TURN);
    let run = drive_run(&install, &["go", &format!("{INTO_THE_TURN}/exit")], false);
    assert!(
        run.exit.is_some(),
        "Meka was still running the turn after the screen left: {:#?}",
        run.screens
    );
}

/// Three Ctrl+C presses with nothing running leave the way `/exit` does, with the interrupt's
/// status: the host's own teardown runs rather than the screen cutting the process short.
#[test]
fn the_third_interrupt_press_leaves_with_status_130() {
    let install = screen_install("read", "", "");
    install.write_script(TWO_TURNS);
    let run = drive_run(&install, &["\x03", "\x03", "\x03"], false);
    assert_eq!(run.exit, Some(130), "{:#?}", run.screens);
}

/// Where the terminal speaks the kitty keyboard protocol, the screen asks for its disambiguated
/// keys, and Shift+Enter is then a newline in the composer rather than Enter.
#[test]
fn shift_enter_is_a_newline_under_the_kitty_keyboard_protocol() {
    let install = screen_install("read", "", "");
    install.write_script(TWO_TURNS);
    let run = drive_run(&install, &["one\x1b[13;2utwo", "/exit"], true);
    assert!(run.enhanced, "the screen asked for the protocol");
    let rows = final_screen(&run.screens);
    assert!(
        rows.iter().any(|row| row == "▎ one") && rows.iter().any(|row| row == "▎ two"),
        "the prompt is two lines: {rows:#?}"
    );
    let plain = drive_run(&install, &["/exit"], false);
    assert!(
        !plain.enhanced,
        "a terminal that does not speak it is not asked"
    );
}

/// A paste that is one path to an image file attaches the file, and Enter sends it with the
/// prompt: the transcript draws the picture, a 2x2 image as one row of two half-blocks at the
/// text edge, and the path is never typed.
#[test]
fn a_pasted_image_path_is_attached_and_sent() {
    let install = screen_install("read", "", "");
    let paste = pasted_png(&install);
    let screens = run_screen(&install, TWO_TURNS, &[&paste, "", "/exit"]);
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row == "  ▀▀"),
        "the image went with the prompt: {rows:#?}"
    );
    assert!(
        rows.iter().any(|row| row == "  First answer."),
        "the turn ran on it: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains("dot.png")),
        "the path was attached, not typed: {rows:#?}"
    );
}

/// A pasted path to a small PNG in the install's working directory, as the bracketed paste that
/// attaches it.
fn pasted_png(install: &Install) -> String {
    let path = install.work_dir().join("dot.png");
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        2,
        2,
        image::Rgba([255, 0, 0, 255]),
    ))
    .write_to(&mut png, image::ImageFormat::Png)
    .expect("a png");
    std::fs::write(&path, png.into_inner()).expect("write the png");
    format!("\x1b[200~{}\x1b[201~", path.display())
}

/// A line that names no command is refused with an image attached as it is without one, and the
/// line and the image stay in the composer, where they would otherwise reach the model.
#[test]
fn an_unknown_command_typed_with_an_image_is_refused() {
    let install = screen_install("read", "", "");
    let paste = pasted_png(&install);
    let screens = run_screen(&install, TWO_TURNS, &[&paste, "/nosuch x", "\x1b", "/exit"]);
    assert!(
        screens[2]
            .iter()
            .any(|row| row.contains("Unknown command: /nosuch;")),
        "refused as unknown: {:#?}",
        screens[2]
    );
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row.contains("dot.png")),
        "the image is still attached: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|row| row == "  First answer."),
        "nothing went to the model: {rows:#?}"
    );
}

/// A shell command typed with an image attached runs and takes no image: the image waits in the
/// composer for the next prompt rather than going to the model with the command line.
#[test]
fn a_shell_command_typed_with_an_image_runs_and_leaves_it_attached() {
    let install = screen_install("read", "", "");
    let paste = pasted_png(&install);
    let screens = run_screen(&install, TWO_TURNS, &[
        &paste,
        "!echo shell-with-image",
        "/exit",
    ]);
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row == "  shell-with-image"),
        "the command ran: {rows:#?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("dot.png")),
        "the image is still attached: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|row| row == "  First answer."),
        "nothing went to the model: {rows:#?}"
    );
}

/// The same while a turn runs: the shell command is not refused for the image a busy turn cannot
/// take, since it takes none.
#[test]
fn a_shell_command_typed_with_an_image_runs_while_a_turn_does() {
    const LONG_ANSWER: &str = r#"[
 [{"type":"sleep","ms":15000},
  {"type":"text","text":"done at last"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let install = screen_install("read", "", "");
    let paste = pasted_png(&install);
    let screens = run_screen(&install, LONG_ANSWER, &[
        "hi",
        &format!("{INTO_THE_TURN}{paste}"),
        &format!("{INTO_THE_TURN}!echo busy-shell"),
        &format!("{INTO_THE_TURN}/exit"),
    ]);
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row == "  busy-shell"),
        "the command ran: {rows:#?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("dot.png")),
        "the image is still attached: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|row| row == "  done at last"),
        "the turn was still running: {rows:#?}"
    );
}

/// An invocation the host refuses, here a skill that is not installed, hands the image it took
/// back to the composer.
#[test]
fn a_refused_invocation_gives_its_image_back() {
    let install = screen_install("read", "", "");
    let paste = pasted_png(&install);
    let screens = run_screen(&install, TWO_TURNS, &[
        &paste,
        "/skill nosuch",
        "\x1b",
        "/exit",
    ]);
    assert!(
        screens[2].iter().any(|row| row.contains("nosuch")),
        "the skill is refused: {:#?}",
        screens[2]
    );
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row.contains("dot.png")),
        "the image is back in the composer: {rows:#?}"
    );
}

/// `/mcp reconnect` with no MCP server running answers and leaves the screen ready, so the next
/// prompt runs rather than waiting on a command that never said it was done.
#[test]
fn a_reconnect_with_no_mcp_server_leaves_the_screen_ready() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &[
        "/mcp reconnect nosuch",
        "\x1b",
        "hi",
        "/exit",
    ]);
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row == "  First answer."),
        "the prompt after the reconnect ran: {rows:#?}"
    );
}

/// A line whose `/` no command name follows, such as a pasted compiler error, goes to the agent,
/// and so does a line that opens with a space; a mistyped command is still refused.
#[test]
fn a_slash_line_that_names_no_command_goes_to_the_agent() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &[
        "/home/u/src/crypto.cpp:417:50: error: deprecated",
        " /etc is full",
        "/stauts",
        "\x1b",
        "/exit",
    ]);
    let rows = final_screen(&screens);
    assert!(
        rows.iter()
            .any(|row| row == "▎ /home/u/src/crypto.cpp:417:50: error: deprecated")
            && rows.iter().any(|row| row == "  First answer."),
        "the pasted error went to the agent: {rows:#?}"
    );
    assert!(
        rows.iter().any(|row| row == "▎ /etc is full")
            && rows.iter().any(|row| row == "  Second answer."),
        "the line behind a space went to the agent: {rows:#?}"
    );
    assert!(
        screens[3]
            .iter()
            .any(|row| row.contains("Unknown command: /stauts;")),
        "a mistyped command is refused: {:#?}",
        screens[3]
    );
}

/// Only the shell mode runs a command: a `!` line pasted into the composer goes to the agent as
/// words, and recalled it goes there again rather than coming back in the shell mode.
#[test]
fn a_pasted_bang_line_is_words_and_recalled_as_words() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &[
        "\x1b[200~!echo pasted-bang\x1b[201~",
        "\r",
        "\x1b[A",
        "/exit",
    ]);
    let rows = final_screen(&screens);
    assert!(
        rows.iter()
            .filter(|row| *row == "▎ !echo pasted-bang")
            .count()
            == 2
            && rows.iter().any(|row| row == "  First answer.")
            && rows.iter().any(|row| row == "  Second answer."),
        "the line went to the agent twice: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|row| row == "  pasted-bang"),
        "no shell ran it: {rows:#?}"
    );
}

/// `!` into the empty composer is the shell mode: the status row says so in place of the level,
/// and what is typed next runs as a command.
#[test]
fn a_bang_enters_the_shell_mode_and_enter_runs_the_command() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &["!", "echo shell-mode-ran", "/exit"]);
    let armed = &screens[1];
    assert!(
        armed
            .last()
            .is_some_and(|row| row.starts_with("  Run command in shell") && !row.contains("read")),
        "the status row says what Enter will do in place of the level: {armed:#?}"
    );
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row == "▎ !echo shell-mode-ran")
            && rows.iter().any(|row| row == "  shell-mode-ran"),
        "the command ran and its output is on the transcript: {rows:#?}"
    );
}

/// A `!command` runs beside the screen rather than holding it, and Esc kills it with what it
/// started: the command's own prompt row stays, `! Interrupted` marks the stop, and nothing it
/// would have printed after arrives.
#[test]
fn esc_stops_a_running_shell_command() {
    let install = screen_install("read", "", "");
    install.write_script(TWO_TURNS);
    let started = Instant::now();
    let run = drive_run(
        &install,
        &[
            "!sleep 30; echo survived",
            &format!("{INTO_THE_TURN}\x1b"),
            "/exit",
        ],
        false,
    );
    let rows = final_screen(&run.screens);
    assert!(
        rows.iter().any(|row| row == "▎ !sleep 30; echo survived"),
        "the command is on the transcript: {rows:#?}"
    );
    assert!(
        rows.iter().any(|row| row == "! Interrupted"),
        "the stop is marked where a stopped turn's is: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|row| row == "  survived"),
        "what the command would have gone on to print never arrives: {rows:#?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(25),
        "the command was killed rather than waited out: {:?}",
        started.elapsed()
    );
    assert_eq!(run.exit, Some(0), "{rows:#?}");
}

/// The terminal going away is a hangup: the screen leaves the way it does on a key, so the
/// `!command` it was running dies with it rather than being left behind, and the process ends on
/// its own exit, the interrupted one, rather than aborting on the dead terminal.
#[test]
fn a_hangup_kills_the_running_command_and_leaves() {
    let (exit, survivors, screens) = terminal_taken_away(false);
    assert_eq!(
        exit,
        Some(130),
        "the hangup is an interrupted leave: {screens:#?}"
    );
    assert!(survivors.is_empty(), "the command died with the screen");
}

/// The same end when no signal says the terminal is gone and only the reads and writes do, which
/// is the order macOS notices a closed pty in, and what a terminal held through another process
/// looks like anywhere.
#[test]
fn a_terminal_that_dies_without_a_signal_leaves_the_same_way() {
    let (exit, survivors, screens) = terminal_taken_away(true);
    assert_eq!(
        exit,
        Some(130),
        "the dead terminal is an interrupted leave: {screens:#?}"
    );
    assert!(survivors.is_empty(), "the command died with the screen");
}

/// A terminal that dies with no signal to say so while an inbox turn runs is the process leaving,
/// as a hangup is, and not a person stopping the turn: the item the turn was opened on waits for
/// the next start rather than being withdrawn.
#[test]
fn a_terminal_that_dies_during_an_inbox_turn_leaves_its_item_waiting() {
    // Nothing streams ahead of the wait, so the stop leaves nothing of a reply to keep.
    const SCRIPT: &str = r#"[
 [{"type":"sleep","ms":60000},
  {"type":"text","text":"NEVER_ANSWERED"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let install = screen_install("read", "", "\n[schedule]\npoll_interval = \"200ms\"\n");
    let session = seed_session(&install, &install.work_dir(), "seed");
    let item = support::plant_inbox_item(&install.database(), &session, "followup", "ITEM_WORDS");
    install.write_script(SCRIPT);
    let (pid, master) = spawn_screen(&install, true);
    let until_running = format!("{AWAITED}ITEM_WORDS{AWAITED}{KEYS_ONLY}");
    let screens = pump(master, &[&until_running], false, COLUMNS).screens;
    // SAFETY: closing the master takes the terminal away; nothing reads it after.
    unsafe {
        libc::close(master);
    }
    let exit = reap(pid, None);
    assert_eq!(exit, Some(130), "{screens:#?}");
    let stamps: (Option<String>, Option<String>) = rusqlite::Connection::open(install.database())
        .expect("open the store")
        .query_row(
            "SELECT appended_at, withdrawn_at FROM inbox_items WHERE id = ?1",
            [&item],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the item");
    assert_eq!(stamps, (None, None), "the item waits: {screens:#?}");
}

/// A screen at rest notices too: it draws nothing, so no write fails, and it is the terminal's own
/// hang-up that tells it. It leaves as it does on the signal, instead of staying behind with its
/// reader spinning on a terminal that answers nothing.
#[test]
fn a_screen_at_rest_leaves_when_its_terminal_dies_without_a_signal() {
    let install = screen_install("read", "", "");
    let (pid, master) = spawn_screen(&install, true);
    let until_drawn = format!("{AWAITED}Meka v{AWAITED}{KEYS_ONLY}");
    let screens = pump(master, &[&until_drawn], false, COLUMNS).screens;
    // SAFETY: closing the master takes the terminal away; nothing reads it after.
    unsafe {
        libc::close(master);
    }
    let exit = reap(pid, None);
    assert_eq!(
        exit,
        Some(130),
        "the dead terminal is an interrupted leave: {screens:#?}"
    );
}

/// A resize repaints the whole screen as one synchronized update: the clear ratatui writes at a new
/// size lands inside it, so a terminal that honors one never shows the cleared screen, and nothing
/// the terminal held before survives the frame after it, whatever its reflow left.
#[test]
fn a_resize_repaints_in_one_synchronized_update() {
    let install = screen_install("read", "", "");
    install.write_script(TWO_TURNS);
    let mut master: RawFd = -1;
    let size = libc::winsize {
        ws_row: ROWS,
        ws_col: COLUMNS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let prepared = PreparedExec::meka(&install, &["-r"]);
    // SAFETY: as in `drive_run_sized`.
    let pid = unsafe {
        libc::forkpty(
            &mut master,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &size as *const libc::winsize as *mut libc::winsize,
        )
    };
    assert!(pid >= 0, "forkpty failed");
    if pid == 0 {
        // SAFETY: as in `drive_run_sized`.
        unsafe { prepared.exec() }
    }
    keep_master_here(master);
    // Everything the child writes until it has been quiet for `quiet`, or the deadline.
    let read_until_quiet = |quiet: Duration| -> Vec<u8> {
        let mut raw = Vec::new();
        let mut buffer = [0u8; 65536];
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut last = Instant::now();
        while Instant::now() < deadline && last.elapsed() < quiet {
            // SAFETY: `master` is open, and the buffer outlives the call.
            let read = unsafe {
                let mut poll = libc::pollfd {
                    fd: master,
                    events: libc::POLLIN,
                    revents: 0,
                };
                if libc::poll(&mut poll, 1, 50) > 0 && poll.revents & libc::POLLIN != 0 {
                    libc::read(master, buffer.as_mut_ptr().cast(), buffer.len())
                } else {
                    -1
                }
            };
            if read > 0 {
                raw.extend_from_slice(&buffer[..read as usize]);
                last = Instant::now();
            }
        }
        raw
    };
    let narrower = COLUMNS - 30;
    let mut parser = vt100::Parser::new(screen_size(ROWS), screen_size(COLUMNS), 0);
    // Until the screen has stood still with its bottom row drawn: a resize sent sooner lands before
    // the screen is up, and what follows it is the first frame rather than a repaint.
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline
        && !rows_of(&parser)
            .last()
            .is_some_and(|row| is_bottom_row(row))
    {
        parser.process(&read_until_quiet(Duration::from_millis(2500)));
    }
    parser
        .screen_mut()
        .set_size(screen_size(ROWS), screen_size(narrower));
    for row in 1..=ROWS {
        parser.process(
            format!("\x1b[{row};1H{}", "\u{2592}".repeat(usize::from(narrower))).as_bytes(),
        );
    }
    let resized = libc::winsize {
        ws_row: ROWS,
        ws_col: narrower,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `master` is open; the kernel tells the child of the new size with a SIGWINCH.
    unsafe {
        libc::ioctl(master, libc::TIOCSWINSZ, &resized as *const libc::winsize);
    }
    let redraw = read_until_quiet(Duration::from_millis(1000));
    parser.process(&redraw);
    let rows: Vec<String> = parser.screen().rows(0, narrower).collect();
    // SAFETY: the master is closed and the child reaped here and nowhere else.
    unsafe {
        libc::close(master);
        libc::kill(pid, libc::SIGKILL);
        let mut status = 0;
        libc::waitpid(pid, &mut status, 0);
    }
    assert!(!redraw.is_empty(), "the resize is redrawn");
    let at = |marker: &[u8]| -> Vec<usize> {
        redraw
            .windows(marker.len())
            .enumerate()
            .filter(|(_, window)| *window == marker)
            .map(|(index, _)| index)
            .collect()
    };
    let (opens, closes, clears) = (at(b"\x1b[?2026h"), at(b"\x1b[?2026l"), at(b"\x1b[2J"));
    assert!(!clears.is_empty(), "a new size is repainted from a clear");
    assert!(
        clears.iter().all(|clear| opens
            .iter()
            .zip(&closes)
            .any(|(open, close)| open < clear && clear < close)),
        "every clear is inside a synchronized update: opens {opens:?}, closes {closes:?}, clears \
         {clears:?}"
    );
    assert!(
        rows.iter().all(|row| !row.contains('\u{2592}')),
        "every cell is written: {rows:#?}"
    );
}

/// Run the screen with a `!command` going, then close the terminal under it: the exit status it
/// ends with (`None` when it had to be killed), the command's surviving pids, and the screens.
/// With `detached`, the child lets go of the terminal as its controlling one first, so closing
/// it sends no hangup and only the failing reads and writes tell.
fn terminal_taken_away(detached: bool) -> (Option<i32>, Vec<i32>, Screens) {
    let install = screen_install("read", "", "");
    install.write_script(TWO_TURNS);
    // One marker per variant, so neither test reads the other's command as its own.
    let marker = marker(if detached { "322" } else { "321" });
    let mut master: RawFd = -1;
    let size = libc::winsize {
        ws_row: ROWS,
        ws_col: COLUMNS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let prepared = PreparedExec::meka(&install, &["-r"]);
    // SAFETY: as in `drive_run`.
    let pid = unsafe {
        libc::forkpty(
            &mut master,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &size as *const libc::winsize as *mut libc::winsize,
        )
    };
    assert!(pid >= 0, "forkpty failed");
    if pid == 0 {
        // SAFETY: the child of a threaded process: async-signal-safe calls only. A session leader
        // letting go of its terminal is sent the hangup itself, so it is ignored for that moment.
        unsafe {
            if detached {
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
                libc::ioctl(0, libc::TIOCNOTTY);
                libc::signal(libc::SIGHUP, libc::SIG_DFL);
            }
            prepared.exec()
        }
    }
    keep_master_here(master);
    let screens = pump(master, &[&format!("!{marker}")], false, COLUMNS).screens;
    assert!(
        !processes_running(&marker).is_empty(),
        "the command runs before the terminal goes: {screens:#?}"
    );
    // SAFETY: closing the master takes the terminal away; the child is reaped here and nowhere
    // else.
    let exit = unsafe {
        libc::close(master);
        let mut status = 0;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if libc::waitpid(pid, &mut status, libc::WNOHANG) == pid {
                break Some(if libc::WIFEXITED(status) {
                    libc::WEXITSTATUS(status)
                } else {
                    -1
                });
            }
            if Instant::now() > deadline {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &mut status, 0);
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let survivors = processes_running(&marker);
    for survivor in &survivors {
        // SAFETY: a pid this test's own command line marks, found just above.
        unsafe {
            libc::kill(*survivor, libc::SIGKILL);
        }
    }
    (exit, survivors, screens)
}

/// The command line of a command a test of this run starts and then finds among every process on
/// the machine, `tag` telling the tests apart: a `sleep` of five minutes whose fraction holds this
/// run's process id, ten digits wide, then `tag`. Two runs' markers are the same length up to their
/// tags, so one is part of another only when the two pids are equal; and a marker without a pid
/// (`sleep 300.321`) is part of none, the digit after the point being a zero. Two runs of
/// the suite at once never take each other's commands for their own.
fn marker(tag: &str) -> String {
    format!("sleep 300.{:010}{tag}", std::process::id())
}

/// The pids whose command line carries `marker`.
fn processes_running(marker: &str) -> Vec<i32> {
    // `/proc` where there is one; macOS has none, and `ps` answers the same question there.
    if let Ok(entries) = std::fs::read_dir("/proc") {
        let mut found = Vec::new();
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
                continue;
            };
            let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            if String::from_utf8_lossy(&cmdline)
                .replace('\0', " ")
                .contains(marker)
            {
                found.push(pid);
            }
        }
        return found;
    }
    let Ok(listed) = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,args="])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter_map(|line| {
            let (pid, command) = line.trim_start().split_once(' ')?;
            command.contains(marker).then(|| pid.parse().ok()).flatten()
        })
        .collect()
}

/// Start the screen with `-r` on a pty of its own: its pid and the master. With `detached`, the
/// child lets go of the terminal as its controlling one first, as in `terminal_taken_away`.
fn spawn_screen(install: &Install, detached: bool) -> (libc::pid_t, RawFd) {
    let mut master: RawFd = -1;
    let size = libc::winsize {
        ws_row: ROWS,
        ws_col: COLUMNS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let prepared = PreparedExec::meka(install, &["-r"]);
    // SAFETY: as in `drive_run`.
    let pid = unsafe {
        libc::forkpty(
            &mut master,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &size as *const libc::winsize as *mut libc::winsize,
        )
    };
    assert!(pid >= 0, "forkpty failed");
    if pid == 0 {
        // SAFETY: as in `terminal_taken_away`.
        unsafe {
            if detached {
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
                libc::ioctl(0, libc::TIOCNOTTY);
                libc::signal(libc::SIGHUP, libc::SIG_DFL);
            }
            prepared.exec()
        }
    }
    keep_master_here(master);
    (pid, master)
}

/// Wait for the screen `pid` to exit: the status it exited with, or `None` when it had to be
/// killed. With a master and keys, the keys are typed first and the terminal is read while the
/// screen leaves, since on macOS a process cannot finish exiting while its terminal holds output
/// nobody has read, and the master is closed once it has; without, the terminal is already gone.
fn reap(pid: libc::pid_t, typed: Option<(RawFd, &str)>) -> Option<i32> {
    if let Some((master, keys)) = typed {
        write_all(master, keys.as_bytes());
    }
    // SAFETY: `pid` is a child this process forked, reaped here and nowhere else, and a master
    // handed in is open until the close below.
    unsafe {
        let mut status = 0;
        let mut written = [0u8; 65536];
        let deadline = Instant::now() + Duration::from_secs(30);
        let exit = loop {
            if libc::waitpid(pid, &mut status, libc::WNOHANG) == pid {
                break Some(if libc::WIFEXITED(status) {
                    libc::WEXITSTATUS(status)
                } else {
                    -1
                });
            }
            if Instant::now() > deadline {
                break None;
            }
            match typed {
                Some((master, _)) => {
                    let mut poll = libc::pollfd {
                        fd: master,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    if libc::poll(&mut poll, 1, 50) > 0 && poll.revents & libc::POLLIN != 0 {
                        libc::read(master, written.as_mut_ptr().cast(), written.len());
                    }
                }
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        if let Some((master, _)) = typed {
            libc::close(master);
        }
        if exit.is_none() {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, &mut status, 0);
        }
        exit
    }
}

const TWO_WRITES_AT_ONCE: &str = r#"[
 [{"type":"tool_use_start","id":"t1","name":"file_write"},
  {"type":"tool_use_end","input":{"path":"a.txt","content":"a"}},
  {"type":"tool_use_start","id":"t2","name":"file_write"},
  {"type":"tool_use_end","input":{"path":"b.txt","content":"b"}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"wrote both"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;

/// Two calls dispatched together both ask, one after the other, in whichever order their
/// futures reach the screen: the second waits behind the first rather than replacing it, so
/// each answer lands on the call it was given to and both writes run.
#[test]
fn two_calls_that_ask_at_once_are_asked_in_turn() {
    let install = screen_install("read", "", "");
    let allow = format!("{INTO_THE_TURN}y");
    let screens = run_screen(&install, TWO_WRITES_AT_ONCE, &[
        "/approvals on",
        "write both",
        &allow,
        &allow,
        "/exit",
    ]);
    let asked = |screen: &[String]| {
        ["a.txt", "b.txt"]
            .into_iter()
            .find(|file| screen.iter().any(|row| row == &format!("  │ path: {file}")))
    };
    let first = asked(&screens[2]).unwrap_or_else(|| panic!("one call is put: {:#?}", screens[2]));
    let second = asked(&screens[3]).unwrap_or_else(|| {
        panic!(
            "the other call is put once the first is answered: {:#?}",
            screens[3]
        )
    });
    assert_ne!(first, second, "each call is put once: {:#?}", screens[3]);
    let rows = final_screen(&screens);
    assert_eq!(
        rows.iter()
            .filter(|row| *row == "• file_write allowed")
            .count(),
        2,
        "each answer is one row: {rows:#?}"
    );
    let work = install.root().join("work");
    assert!(
        work.join("a.txt").exists() && work.join("b.txt").exists(),
        "both writes ran: {rows:#?}"
    );
}

const SLOW_ANSWER: &str = r#"[
 [{"type":"sleep","ms":4000},
  {"type":"text","text":"done at last"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;

/// While the agent works, a row of its own above the composer, under the blank line, turns a
/// spinner and says what the agent is doing, for how long, and that Esc stops it; the row goes
/// when the turn ends.
#[test]
fn the_row_above_the_composer_says_what_the_agent_is_doing() {
    let install = screen_install("read", "", "");
    // Ctrl+L redraws and changes nothing, so each one is a capture: the first a second and a
    // half into the turn, the others once it has ended. Pressed mid-turn, it is also the redraw
    // that must not wait on the terminal for anything.
    let redraw = format!("{INTO_THE_TURN}\x0c");
    let screens = run_screen(&install, SLOW_ANSWER, &[
        "hi", &redraw, "\x0c", "\x0c", "/exit",
    ]);
    let working = &screens[1];
    let at = working
        .iter()
        .position(|row| is_working_row(row))
        .unwrap_or_else(|| panic!("a working row mid-turn: {working:#?}"));
    let words = working[at]
        .get(working[at].find(' ').unwrap_or(0) + 1..)
        .unwrap_or("");
    let seconds = words
        .strip_prefix("Working · ")
        .and_then(|rest| rest.strip_suffix("s · Esc to stop"))
        .unwrap_or_else(|| panic!("the row says what runs and for how long: {words:?}"));
    assert!(seconds.parse::<u64>().is_ok(), "{words:?}");
    assert!(
        working[at + 1] == half_row_above()
            && working[at + 2].starts_with('▎')
            && working[at + 2].contains("Steer the agent"),
        "the row stands right above the composer, whose padding row comes first: {working:#?}"
    );
    assert!(
        at > 0 && working[at - 1].is_empty(),
        "a blank line keeps the row off the conversation: {working:#?}"
    );
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row == "  done at last"),
        "the turn ended: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|row| is_working_row(row)),
        "the row goes with the turn: {rows:#?}"
    );
}

/// A terminal pastes a line break as the carriage return Enter sends; the composer takes it as
/// the line break it is, so a pasted paragraph is sent as its lines.
#[test]
fn a_pasted_carriage_return_is_a_line_break() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &[
        "\x1b[200~one\rtwo\x1b[201~",
        "/exit",
    ]);
    let rows = final_screen(&screens);
    let at = rows
        .iter()
        .position(|row| row == "▎ one")
        .unwrap_or_else(|| panic!("the first pasted line is the prompt row: {rows:#?}"));
    assert_eq!(
        rows.get(at + 1).map(String::as_str),
        Some("▎ two"),
        "the second line follows it: {rows:#?}"
    );
}

/// `meka -r` with nothing after it opens on the session updated last.
#[test]
fn a_bare_resume_opens_on_the_latest_session() {
    let install = screen_install("read", "", "");
    install.write_script(TWO_TURNS);
    for topic in ["first topic", "second topic"] {
        let status = install
            .meka(&["--oneshot", "-p", topic])
            .current_dir(install.work_dir())
            .status()
            .expect("a scripted run");
        assert!(status.success(), "seeding '{topic}'");
    }
    let run = drive_run_with(&install, &["-r"], &["/exit"], false);
    let opening = &run.screens[0];
    assert!(
        opening.iter().any(|row| row == "▎ second topic")
            && !opening.iter().any(|row| row == "▎ first topic"),
        "the screen opens on the latest session's conversation: {opening:#?}"
    );
    assert_eq!(run.exit, Some(0), "{opening:#?}");
}

/// On a terminal wider than the wire's title allows for, a row of the sessions screen still
/// fills: the title carries as much of the first message as the row holds, cut two columns short
/// of its facts. Ctrl+C closes the sessions screen as Esc does.
#[test]
fn an_ultrawide_row_of_the_sessions_screen_holds_more_of_a_title_than_the_wire_carries() {
    const WIDE: u16 = 300;
    let install = screen_install("read", "", "");
    install.write_script(TWO_TURNS);
    let topic = ["wide"; 65].join(" ");
    let status = install
        .meka(&["--oneshot", "-p", &topic])
        .current_dir(install.work_dir())
        .status()
        .expect("a scripted run");
    assert!(status.success(), "seeding the long topic");
    let run = drive_run_sized(&install, &[], &["/session", "\x03", "/exit"], false, WIDE);
    let opening = &run.screens[1];
    let row = opening
        .iter()
        .find(|row| row.starts_with("   wide wide"))
        .unwrap_or_else(|| panic!("the long title is listed: {opening:#?}"));
    let (_, facts) = row
        .split_once("…  ")
        .unwrap_or_else(|| panic!("the title is cut two columns short of its facts: {row:?}"));
    assert!(
        !facts.starts_with(' ') && facts.ends_with("~/work  default  just now"),
        "the facts follow the title at once: {row:?}"
    );
    assert_eq!(
        row.chars().count(),
        usize::from(WIDE) - 1,
        "the facts end one column short of the edge: {row:?}"
    );
    let rows = final_screen(&run.screens);
    let its_keys = |rows: &[String]| rows.iter().any(|row| row.contains("q to close"));
    assert!(
        its_keys(opening) && !its_keys(rows),
        "Ctrl+C closed the sessions screen: {rows:#?}"
    );
    assert_eq!(run.exit, Some(0), "{opening:#?}");
}

/// `/session` from a running session opens the sessions screen, the stored sessions under their
/// group's heading, newest first, with the cursor on the session the screen is on; Enter on
/// another switches the screen to it: its rows take the place of the one left behind.
#[test]
fn the_sessions_screen_switches_the_running_screen_to_the_pick() {
    let install = screen_install("read", "show_session_id_on_resume = true", "");
    install.write_script(TWO_TURNS);
    let status = install
        .meka(&["--oneshot", "-p", "older topic"])
        .current_dir(install.work_dir())
        .status()
        .expect("a scripted run");
    assert!(status.success());
    let inputs = ["hello", "/session", "\x1b[B", "/exit"];
    let run = drive_run_with(&install, &[], &inputs, false);
    let sessions = &run.screens[2];
    assert!(
        sessions[0] == " No project  2"
            && sessions[1].starts_with(" ● hello  ")
            && sessions[2].starts_with("   older topic  "),
        "the list takes the whole screen, newest first under its group's heading, the session \
         on screen marked: {sessions:#?}"
    );
    assert!(
        sessions.iter().any(|row| row.contains("/ to filter")),
        "the list can be filtered: {sessions:#?}"
    );
    let rows = final_screen(&run.screens);
    assert!(
        rows.iter().any(|row| row == "▎ older topic"),
        "the screen is on the picked session: {rows:#?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.starts_with("• Resuming session ")),
        "and the resume is announced: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|row| row == "▎ hello"),
        "the session left behind is off the screen: {rows:#?}"
    );
    assert_eq!(run.exit, Some(0), "{rows:#?}");
    // The run is on the pick from then on, so it leaves the pick, and the lock and the watchers
    // it keeps are the pick's.
    let listed = install
        .meka(&["session", "list"])
        .current_dir(install.work_dir())
        .output()
        .expect("a listing");
    let listing = String::from_utf8_lossy(&listed.stdout);
    let picked = listing
        .lines()
        .find(|line| line.contains("older topic"))
        .and_then(|line| line.split_whitespace().next())
        .unwrap_or_else(|| panic!("the picked session is listed: {listing}"));
    assert!(
        run.left
            .iter()
            .any(|row| row.starts_with("Leaving session: ") && row.contains(picked)),
        "the run leaves the session it moved to, {picked}: {:#?}",
        run.left
    );
}

/// What a one-shot run seeding a session is answered with.
const SEEDED: &str = r#"[
 [{"type":"text","text":"Seeded."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#;

/// The keys that move the screen to the stored session whose title holds `words`: `/session`
/// opens the sessions screen, and the Enter the driver sends after its filter resumes the first
/// match.
fn resume_keys(words: &str) -> String {
    format!("/session\r/{words}")
}

/// Seed a session with a one-shot run in `directory`, under [`SEEDED`], and return its id.
fn seed_session(install: &Install, directory: &std::path::Path, prompt: &str) -> String {
    install.write_script(SEEDED);
    let status = install
        .meka(&["--oneshot", "-p", prompt])
        .current_dir(directory)
        .status()
        .expect("a scripted run");
    assert!(status.success(), "seeding '{prompt}'");
    rusqlite::Connection::open(install.database())
        .expect("open the store")
        .query_row(
            "SELECT id FROM sessions ORDER BY rowid DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("the seeded session")
}

/// A resume opens the session it moves to as a launch opens one, so the session runs under the
/// standing instructions its own directory gives it, and the one moved back to under its own.
#[test]
fn a_resumed_session_runs_under_its_own_directory_s_instructions() {
    let install = screen_install("read", "", "\n[instructions]\nfiles = [\"RULES.md\"]\n");
    let work = install.work_dir();
    for (name, rule) in [("a", "ALPHA RULE"), ("b", "BETA RULE")] {
        std::fs::create_dir_all(work.join(name)).expect("a project directory");
        std::fs::write(
            work.join(name).join("RULES.md"),
            format!("{rule}: answer.\n"),
        )
        .expect("its rules");
    }
    let alpha = seed_session(&install, &work.join("a"), "seed alpha");
    let beta = seed_session(&install, &work.join("b"), "seed beta");
    install.write_script(
        r#"[
 [{"type":"expect_system_prompt","contains":"ALPHA RULE"},
  {"type":"text","text":"Answered under alpha."},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"expect_system_prompt","contains":"BETA RULE"},
  {"type":"text","text":"Answered under beta."},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"expect_system_prompt","contains":"ALPHA RULE"},
  {"type":"text","text":"Answered under alpha again."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#,
    );
    let run = drive_run_with(
        &install,
        &["-r", &alpha],
        &[
            "first",
            &resume_keys("seed beta"),
            "second",
            &resume_keys("seed alpha"),
            "third",
            "/exit",
        ],
        false,
    );
    let connection = rusqlite::Connection::open(install.database()).expect("open the store");
    let said_in = |session: &str, words: &str| -> bool {
        connection
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE session_id = ?1 AND content LIKE ?2",
                rusqlite::params![session, format!("%{words}%")],
                |row| row.get::<_, i64>(0),
            )
            .expect("count")
            > 0
    };
    assert!(
        said_in(&beta, "Answered under beta."),
        "the resumed session ran under its own directory's file: {:#?}",
        run.screens
    );
    assert!(
        said_in(&alpha, "Answered under alpha again."),
        "and the session moved back to under its own: {:#?}",
        run.screens
    );
    assert_eq!(run.exit, Some(0), "{:#?}", run.screens);
}

/// On the sessions screen Space marks sessions and `d` asks about them: a key other than `y`
/// keeps them, marked still, and `y` removes them from the list and from the store. `r` types a
/// title, which the row shows once Enter takes it, and `/` a filter.
#[test]
fn the_sessions_screen_removes_the_marked_and_renames_by_its_keys() {
    let install = screen_install("read", "", "");
    let work = install.work_dir();
    seed_session(&install, &work, "KEPT_TOPIC");
    seed_session(&install, &work, "FIRST_GONE");
    seed_session(&install, &work, "SECOND_GONE");
    let keys = |keys: &str| format!("{keys}{KEYS_ONLY}");
    let run = drive_run_with(
        &install,
        &[],
        &[
            "/session",
            &keys("  "),
            &keys("d"),
            &keys("n"),
            &keys("d"),
            &keys("y"),
            &keys("r"),
            "Renamed here",
            &keys("/"),
            &keys("zz"),
            "\x1b",
            &keys("q"),
            "/exit",
        ],
        false,
    );
    let screens = &run.screens;
    let listed = |screen: &[String], row: &str| screen.iter().any(|shown| shown.starts_with(row));
    assert!(
        listed(&screens[2], " + SECOND_GONE") && listed(&screens[2], " + FIRST_GONE"),
        "Space marks the session under the cursor and moves on: {:#?}",
        screens[2]
    );
    assert!(
        listed(&screens[3], " Remove 2 sessions and their sub-agents?"),
        "`d` asks about the marked: {:#?}",
        screens[3]
    );
    assert!(
        listed(&screens[4], " + SECOND_GONE") && listed(&screens[4], " 2 marked"),
        "a key other than `y` keeps them, marked: {:#?}",
        screens[4]
    );
    assert_eq!(
        screens[6].first().map(String::as_str),
        Some(" No project  1"),
        "`y` removes them: {:#?}",
        screens[6]
    );
    assert!(listed(&screens[6], "   KEPT_TOPIC"), "{:#?}", screens[6]);
    assert!(
        listed(&screens[7], " Title:"),
        "`r` opens the field: {:#?}",
        screens[7]
    );
    assert!(
        listed(&screens[8], "   Renamed here"),
        "the row shows the title Enter took: {:#?}",
        screens[8]
    );
    assert!(
        listed(&screens[10], " /zz  Enter to resume") && listed(&screens[10], " No sessions match"),
        "`/` opens the filter, which takes what is typed: {:#?}",
        screens[10]
    );
    let titles: Vec<String> = rusqlite::Connection::open(install.database())
        .expect("open the store")
        .prepare("SELECT COALESCE(title, '') FROM sessions")
        .expect("a statement")
        .query_map([], |row| row.get(0))
        .expect("the titles")
        .collect::<Result<_, _>>()
        .expect("each title");
    assert_eq!(
        titles,
        ["Renamed here"],
        "the store holds the session kept, renamed"
    );
    assert_eq!(run.exit, Some(0), "{screens:#?}");
}

/// Ctrl+S opens the sessions screen from the composer, whatever is typed there, and Ctrl+S on the
/// sessions screen closes it, the words typed still in the composer.
#[test]
fn ctrl_s_opens_the_sessions_screen_and_closes_it() {
    let install = screen_install("read", "", "");
    seed_session(&install, &install.work_dir(), "STORED_TOPIC");
    let keys = |keys: &str| format!("{keys}{KEYS_ONLY}");
    let run = drive_run_with(
        &install,
        &[],
        &[
            &keys("a draft"),
            &keys("\x13"),
            &keys("\x13"),
            &keys("\x03"),
            "/exit",
        ],
        false,
    );
    let screens = &run.screens;
    let shows = |screen: &[String], words: &str| screen.iter().any(|row| row.contains(words));
    assert!(
        screens[2]
            .iter()
            .any(|row| row.starts_with("   STORED_TOPIC"))
            && shows(&screens[2], "q to close"),
        "Ctrl+S opens the sessions screen: {:#?}",
        screens[2]
    );
    assert!(
        !shows(&screens[3], "q to close") && shows(&screens[3], "a draft"),
        "and closes it over what was typed: {:#?}",
        screens[3]
    );
    assert_eq!(run.exit, Some(0), "{screens:#?}");
}

/// `d` on the session the screen is on asks about it as about any other, and `y` moves the screen
/// to a new session and removes the one left: the sessions screen stays, that row gone and no
/// other marked as the session on screen, over a transcript with nothing of the session removed,
/// which opens on the banner as a new session does at launch. What is said next takes the banner
/// down and opens a session of its own.
#[test]
fn the_sessions_screen_removes_the_session_the_screen_is_on() {
    let install = screen_install("read", "", "");
    seed_session(&install, &install.work_dir(), "KEPT_TOPIC");
    install.write_script(
        r#"[
 [{"type":"text","text":"On the old one."},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"text","text":"On the new one."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#,
    );
    let keys = |keys: &str| format!("{keys}{KEYS_ONLY}");
    let run = drive_run_with(
        &install,
        &[],
        &[
            "GOING_TOPIC",
            "/session",
            &keys("d"),
            &keys("y"),
            &keys("q"),
            "NEW_TOPIC",
            "/exit",
        ],
        false,
    );
    let screens = &run.screens;
    let shows = |screen: &[String], words: &str| screen.iter().any(|row| row.contains(words));
    assert!(
        screens[2]
            .iter()
            .any(|row| row.starts_with(" ● GOING_TOPIC")),
        "the sessions screen opens on the session the screen is on: {:#?}",
        screens[2]
    );
    assert!(
        shows(&screens[3], " Remove 'GOING_TOPIC' and its sub-agents?"),
        "`d` asks about it: {:#?}",
        screens[3]
    );
    assert!(
        screens[4].first().map(String::as_str) == Some(" No project  1")
            && screens[4]
                .iter()
                .any(|row| row.starts_with("   KEPT_TOPIC"))
            && !shows(&screens[4], "GOING_TOPIC")
            && !shows(&screens[4], "●"),
        "`y` removes it, and the sessions screen stays on no session of its list: {:#?}",
        screens[4]
    );
    assert!(
        !shows(&screens[5], "GOING_TOPIC")
            && !shows(&screens[5], "On the old one.")
            && screens[5][1].starts_with("  Meka v")
            && screens[5][1] == screens[0][1],
        "the transcript is a new session's, the banner alone, as at launch: {:#?}",
        screens[5]
    );
    assert!(
        shows(&screens[6], "▎ NEW_TOPIC")
            && shows(&screens[6], "On the new one.")
            && !shows(&screens[6], "  Meka v"),
        "{:#?}",
        screens[6]
    );
    let connection = rusqlite::Connection::open(install.database()).expect("open the store");
    let count = |sql: &str| -> i64 {
        connection
            .query_row(sql, [], |row| row.get(0))
            .expect("count")
    };
    assert_eq!(
        count("SELECT COUNT(*) FROM sessions"),
        2,
        "the store holds the session kept and the one opened since"
    );
    for (words, stored) in [("GOING_TOPIC", false), ("NEW_TOPIC", true)] {
        let said = count(&format!(
            "SELECT COUNT(*) FROM messages WHERE content LIKE '%{words}%'"
        ));
        assert_eq!(said > 0, stored, "{words}");
    }
    assert_eq!(run.exit, Some(0), "{screens:#?}");
}

/// A resume asked while a turn runs is refused on the sessions screen, which stays, and what it
/// says stands until the next key, whatever that key does there.
#[test]
fn a_refusal_on_the_sessions_screen_goes_with_the_next_key() {
    let install = screen_install("read", "", "");
    seed_session(&install, &install.work_dir(), "the other session");
    let resume = format!("{INTO_THE_TURN}{}", resume_keys("the other session"));
    let unbound = format!("{INTO_THE_TURN}x{KEYS_ONLY}");
    let close = format!("{INTO_THE_TURN}q{KEYS_ONLY}");
    let inputs = ["hi", &resume, &unbound, &close, "/exit"];
    install.write_script(SLOW_ANSWER);
    // On a session of its own: a bare `-r` would open on the one seeded.
    let screens = drive_run_with(&install, &[], &inputs, false).screens;
    let refusal = " Cannot resume a session while a turn is running";
    assert!(
        screens[2].iter().any(|row| row == refusal),
        "the resume is refused on the sessions screen: {:#?}",
        screens[2]
    );
    assert!(
        screens[3].iter().any(|row| row.contains("Enter to resume"))
            && !screens[3].iter().any(|row| row == refusal),
        "a key the sessions screen gives no meaning to takes it away: {:#?}",
        screens[3]
    );
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row == "  done at last"),
        "the screen stayed on its session, whose turn ended on its own: {rows:#?}"
    );
}

/// A switch is refused while the session on screen still runs a background task, a resume on
/// the sessions screen, which stays, and `/fork` in a panel: the screen stays on its session, no
/// copy is made, and the task's report, with what its command printed, lands in the session it
/// was started in.
#[test]
fn a_switch_is_refused_while_a_background_task_runs() {
    let install = screen_install(
        "unrestricted",
        "",
        "\n[background]\nenabled = true\n\n[schedule]\npoll_interval = \"200ms\"\n",
    );
    let other = seed_session(&install, &install.work_dir(), "the other session");
    // The command ends once the screen's own `!touch` says both refusals are on the record.
    install.write_script(
        r#"[
 [{"type":"tool_use_start","id":"t1","name":"shell_execute"},
  {"type":"tool_use_end","input":{"command":"until [ -e released ]; do sleep 0.1; done; echo FINISHED_IN_PLACE","background":true,"timeout_ms":600000}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"Started it."},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"text","text":"Noted the report."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#,
    );
    let run = drive_run_with(
        &install,
        &[],
        &[
            "start it",
            &resume_keys("the other session"),
            &format!("q{KEYS_ONLY}"),
            "/fork",
            "\x1b",
            "!touch released",
            &format!("{AWAITED}Noted the report.{AWAITED}/exit"),
        ],
        false,
    );
    for (screen, door) in [(&run.screens[2], "a resume"), (&run.screens[4], "/fork")] {
        assert!(
            screen.iter().any(|row| row.contains(
                "1 background task(s) still running; stop them with `/task cancel --all`"
            )),
            "{door} is refused while the task runs: {screen:#?}"
        );
    }
    let rows = final_screen(&run.screens);
    assert!(
        rows.iter().any(|row| row == "▎ start it")
            && !rows.iter().any(|row| row.contains("Forked")),
        "the screen stayed on its session: {rows:#?}"
    );
    let connection = rusqlite::Connection::open(install.database()).expect("open the store");
    let sessions: i64 = connection
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .expect("count the sessions");
    assert_eq!(sessions, 2, "no copy was made: {rows:#?}");
    let (session, status, outcome, delivered): (String, String, String, Option<String>) =
        connection
            .query_row(
                "SELECT session_id, status, outcome, delivered_at FROM background_tasks",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("the task's row");
    assert_ne!(session, other, "the task is the session's on screen");
    assert_eq!(status, "completed", "{outcome}");
    assert!(outcome.contains("FINISHED_IN_PLACE"), "{outcome}");
    assert!(delivered.is_some(), "the report was delivered: {rows:#?}");
    let reported: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id = ?1 AND content LIKE \
             '%FINISHED_IN_PLACE%'",
            [&session],
            |row| row.get(0),
        )
        .expect("count");
    assert!(
        reported > 0,
        "the session read what the command printed: {rows:#?}"
    );
    assert_eq!(run.exit, Some(0), "{rows:#?}");
}

/// After a resume, the second Ctrl+C sent from outside stops the background tasks of the session
/// the screen moved to: the listener asks which tasks are the screen's at each press. The screen
/// opens on a session with no row yet, which the resume lets go of as it is.
#[test]
fn the_second_interrupt_from_outside_stops_the_resumed_session_s_tasks() {
    let marker = marker("4142");
    let install = screen_install("unrestricted", "", "\n[background]\nenabled = true\n");
    seed_session(&install, &install.work_dir(), "the other session");
    install.write_script(format!(
        r#"[
 [{{"type":"tool_use_start","id":"t1","name":"shell_execute"}},
  {{"type":"tool_use_end","input":{{"command":"{marker}","background":true,"timeout_ms":600000}}}},
  {{"type":"message_end","stop_reason":"tool_use"}}],
 [{{"type":"text","text":"Started it."}},
  {{"type":"message_end","stop_reason":"end_turn"}}]
]"#
    ));
    let mut master: RawFd = -1;
    let size = libc::winsize {
        ws_row: ROWS,
        ws_col: COLUMNS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let prepared = PreparedExec::meka(&install, &[]);
    // SAFETY: as in `drive_run`.
    let pid = unsafe {
        libc::forkpty(
            &mut master,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &size as *const libc::winsize as *mut libc::winsize,
        )
    };
    assert!(pid >= 0, "forkpty failed");
    if pid == 0 {
        // SAFETY: the child of a threaded process, so only what `PreparedExec::exec` promises.
        unsafe { prepared.exec() }
    }
    keep_master_here(master);
    // The key is the ladder's first press, which the screen answers with a hint and no stop.
    let rows = pump(
        master,
        &[&resume_keys("the other session"), "start it", "\x03"],
        false,
        COLUMNS,
    )
    .left;
    // The task's run starts the command, after the call that asked for it has returned, so the
    // command is waited for rather than expected the moment the screen settles.
    let deadline = Instant::now() + Duration::from_secs(30);
    while processes_running(&marker).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !processes_running(&marker).is_empty(),
        "the command runs in the resumed session: {rows:#?}"
    );
    let connection = rusqlite::Connection::open(install.database()).expect("open the store");
    let status = || -> String {
        connection
            .query_row("SELECT status FROM background_tasks", [], |row| row.get(0))
            .expect("the task's row")
    };
    // SAFETY: `pid` is the child forked above, signaled and reaped here and nowhere else, and
    // `master` is open until the close below.
    let (stopped, exit) = unsafe {
        libc::kill(pid, libc::SIGINT);
        let mut written = [0u8; 65536];
        // The terminal is read while waiting, as in the termination test: a terminal holding
        // output nobody reads can hold the process.
        let mut read_for = |until: &mut dyn FnMut() -> bool| -> bool {
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline {
                if until() {
                    return true;
                }
                let mut poll = libc::pollfd {
                    fd: master,
                    events: libc::POLLIN,
                    revents: 0,
                };
                if libc::poll(&mut poll, 1, 50) > 0 && poll.revents & libc::POLLIN != 0 {
                    libc::read(master, written.as_mut_ptr().cast(), written.len());
                }
            }
            false
        };
        let stopped = read_for(&mut || status() == "canceled");
        write_all(master, b"/exit\r");
        let mut status = 0;
        let exited = read_for(&mut || libc::waitpid(pid, &mut status, libc::WNOHANG) == pid);
        libc::close(master);
        if !exited {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, &mut status, 0);
        }
        (
            stopped,
            exited.then(|| {
                if libc::WIFEXITED(status) {
                    libc::WEXITSTATUS(status)
                } else {
                    -1
                }
            }),
        )
    };
    let survivors = processes_running(&marker);
    for survivor in &survivors {
        // SAFETY: a pid this test's own command line marks, found just above.
        unsafe {
            libc::kill(*survivor, libc::SIGKILL);
        }
    }
    assert!(stopped, "the second press stopped the task: {}", status());
    assert!(survivors.is_empty(), "the command died with its task");
    assert_eq!(exit, Some(0), "{rows:#?}");
}

/// After a resume, what the screen records lands on the row of the session it moved to, and the
/// status row reads that session's cells: `/cd` resolves against the resumed session's directory,
/// the row of the session left keeps its own.
#[test]
fn a_change_after_resume_lands_on_the_resumed_session() {
    let install = screen_install("read", "", "");
    let work = install.work_dir();
    std::fs::create_dir_all(work.join("b").join("deeper")).expect("a directory to move to");
    let other = seed_session(&install, &work.join("b"), "the other session");
    let run = drive_run_with(
        &install,
        &[],
        &[
            "hello",
            &resume_keys("the other session"),
            "/cd deeper",
            "/exit",
        ],
        false,
    );
    let rows = final_screen(&run.screens);
    assert!(
        rows.iter().any(|row| row.contains("work/b/deeper")),
        "the status row shows the resumed session's directory: {rows:#?}"
    );
    let connection = rusqlite::Connection::open(install.database()).expect("open the store");
    let directory = |session: &str| -> String {
        connection
            .query_row(
                "SELECT working_directory FROM sessions WHERE id = ?1",
                [session],
                |row| row.get(0),
            )
            .expect("the session's directory")
    };
    assert!(
        directory(&other).ends_with("b/deeper"),
        "the move is on the resumed session's row: {}",
        directory(&other)
    );
    let left: String = connection
        .query_row(
            "SELECT working_directory FROM sessions WHERE id != ?1",
            [&other],
            |row| row.get(0),
        )
        .expect("the session left");
    assert!(
        left.ends_with("work"),
        "the session left keeps its own: {left}"
    );
    assert_eq!(run.exit, Some(0), "{rows:#?}");
}

/// A resume shows the checklist the session it moves to was left with, as `meka -r` does, when the
/// log drew the list last further back than the first page the screen reads of it.
#[test]
fn a_resume_shows_the_checklist_the_session_was_left_with_past_its_first_page() {
    let install = screen_install("read", "fold_steps = false", "");
    let mut rounds = vec![
        serde_json::json!([
            {"type": "tool_use_start", "id": "c1", "name": "checklist_add"},
            {"type": "tool_use_end", "input": {"items": ["ask Sam"]}},
            {"type": "message_end", "stop_reason": "tool_use"},
        ]),
        serde_json::json!([
            {"type": "tool_use_start", "id": "c2", "name": "checklist_edit"},
            {"type": "tool_use_end", "input": {"id": 1, "status": "deferred", "reason": "waiting on Sam"}},
            {"type": "message_end", "stop_reason": "tool_use"},
        ]),
    ];
    // Two rows of the log each, enough to push the list's rows past the first page.
    for call in 0..120 {
        rounds.push(serde_json::json!([
            {"type": "tool_use_start", "id": format!("s{call}"), "name": "schedule_list"},
            {"type": "tool_use_end", "input": {}},
            {"type": "message_end", "stop_reason": "tool_use"},
        ]));
    }
    rounds.push(serde_json::json!([
        {"type": "text", "text": "Planned."},
        {"type": "message_end", "stop_reason": "end_turn"},
    ]));
    install.write_script(serde_json::Value::Array(rounds));
    let status = install
        .meka(&["--oneshot", "-p", "plan it"])
        .current_dir(install.work_dir())
        .status()
        .expect("a scripted run");
    assert!(status.success(), "seeding the planned session");
    let run = drive_run_with(&install, &[], &[&resume_keys("plan it"), "/exit"], false);
    let rows = final_screen(&run.screens);
    assert!(
        rows.iter().any(|row| row == "  Planned."),
        "the screen is on the planned session: {rows:#?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.contains("» ask Sam (waiting on Sam)")),
        "and shows the list it was left with: {rows:#?}"
    );
    assert_eq!(run.exit, Some(0), "{rows:#?}");
}

/// A resume back to a session says a background report on its first page as the live run said
/// it, naming the task and how it ended, as `meka -r` does.
#[test]
fn a_resume_names_the_task_a_report_on_the_first_page_came_from() {
    let install = screen_install(
        "unrestricted",
        "",
        "\n[background]\nenabled = true\n\n[schedule]\npoll_interval = \"200ms\"\n",
    );
    seed_session(&install, &install.work_dir(), "the other session");
    install.write_script(
        r#"[
 [{"type":"tool_use_start","id":"t1","name":"shell_execute"},
  {"type":"tool_use_end","input":{"command":"echo REPORTED","background":true,"timeout_ms":60000}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"Started it."},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"text","text":"Noted the report."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#,
    );
    let live = drive_run_with(
        &install,
        &[],
        &[
            "start it",
            &format!("{AWAITED}Noted the report.{AWAITED}/exit"),
        ],
        false,
    );
    let report_row = |rows: &[String]| -> Option<String> {
        rows.iter()
            .find(|row| row.starts_with("• Background task "))
            .cloned()
    };
    let said = report_row(final_screen(&live.screens));
    assert!(
        said.as_ref()
            .is_some_and(|row| row != "• Background task report"),
        "the live run names the task: {:#?}",
        live.screens
    );
    let reported: String = rusqlite::Connection::open(install.database())
        .expect("open the store")
        .query_row("SELECT session_id FROM background_tasks", [], |row| {
            row.get(0)
        })
        .expect("the task's session");
    let run = drive_run_with(
        &install,
        &["-r", &reported],
        &[
            &format!(
                "{AWAITED}Noted the report.{AWAITED}{}",
                resume_keys("the other session")
            ),
            &format!("{AWAITED}Seeded.{AWAITED}{}", resume_keys("start it")),
            &format!("{AWAITED}Noted the report.{AWAITED}/exit"),
        ],
        false,
    );
    assert_eq!(report_row(&run.screens[0]), said, "{:#?}", run.screens);
    let rows = final_screen(&run.screens);
    assert_eq!(
        report_row(rows),
        said,
        "the first page after a resume says it as the live run did: {rows:#?}"
    );
    assert_eq!(run.exit, Some(0), "{rows:#?}");
}

/// What opening a session warns of is on the screen after a resume moves to it, as it is after
/// `meka -r`. Whether the warning is drawn before or after the switch lets the old transcript go
/// is a matter of a frame; the transcript's own test holds both orders.
#[test]
fn resume_keeps_what_opening_the_session_warned_of() {
    let install = screen_install("read", "", "");
    let gone = install.work_dir().join("gone");
    std::fs::create_dir_all(&gone).expect("a directory to record");
    seed_session(&install, &gone, "the other session");
    std::fs::remove_dir_all(&gone).expect("the directory goes");
    let inputs = [&resume_keys("the other session"), "/exit"];
    let run = drive_run_with(&install, &[], &inputs, false);
    let rows = final_screen(&run.screens);
    // The warning wraps, so it is read across the rows it was drawn on.
    let drawn = rows
        .iter()
        .flat_map(|row| row.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        rows.iter().any(|row| row == "  Seeded."),
        "the screen is on the resumed session: {rows:#?}"
    );
    assert!(
        drawn.contains("which no longer exists; opening in"),
        "the warning the opening raised is shown: {rows:#?}"
    );
    assert_eq!(run.exit, Some(0), "{rows:#?}");
}

/// A switch asked for right behind `/task cancel --all` is made: a task that has been told to
/// stop is no longer one the switch waits for, even while its command, which ignores the polite
/// signal, is still being ended.
#[test]
fn a_switch_right_after_the_tasks_were_canceled_is_made() {
    let marker = marker("5772");
    let install = screen_install("unrestricted", "", "\n[background]\nenabled = true\n");
    seed_session(&install, &install.work_dir(), "the other session");
    install.write_script(format!(
        r#"[
 [{{"type":"tool_use_start","id":"t1","name":"shell_execute"}},
  {{"type":"tool_use_end","input":{{"command":"trap '' TERM; {marker}","background":true,"timeout_ms":600000}}}},
  {{"type":"message_end","stop_reason":"tool_use"}}],
 [{{"type":"text","text":"Started it."}},
  {{"type":"message_end","stop_reason":"end_turn"}}]
]"#
    ));
    // One write: the cancel, Enter, and the keys of the switch, so the switch is asked for while
    // the task is still on its way out.
    let run = drive_run_with(
        &install,
        &[],
        &[
            "start it",
            &format!("/task cancel --all\r{}", resume_keys("the other session")),
            "/exit",
        ],
        false,
    );
    let survivors = processes_running(&marker);
    for survivor in &survivors {
        // SAFETY: a pid this test's own command line marks, found just above.
        unsafe {
            libc::kill(*survivor, libc::SIGKILL);
        }
    }
    let rows = final_screen(&run.screens);
    assert!(
        rows.iter().any(|row| row == "  Seeded."),
        "the screen moved to the other session: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains("still running")),
        "and was not told to stop what it had just stopped: {rows:#?}"
    );
    let status: String = rusqlite::Connection::open(install.database())
        .expect("open the store")
        .query_row("SELECT status FROM background_tasks", [], |row| row.get(0))
        .expect("the task's row");
    assert_eq!(status, "canceled", "{rows:#?}");
    assert!(survivors.is_empty(), "the command was ended: {survivors:?}");
    assert_eq!(run.exit, Some(0), "{rows:#?}");
}

/// Words sent right behind a `/fork`, before the host has ended the switch, open a turn on the
/// copy the switch ends on: they are not left as a steer for the session let go.
#[test]
fn words_sent_during_a_switch_run_on_the_session_moved_to() {
    let install = screen_install("read", "", "");
    install.write_script(
        r#"[
 [{"type":"text","text":"First."},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"text","text":"Said there."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#,
    );
    // One write: the command, Enter, and the words, with the driver's Enter after them, so the
    // words reach the screen while the host is still opening the copy.
    let run = drive_run_with(
        &install,
        &[],
        &[
            "hello",
            "/fork\rsay it there",
            &format!("{AWAITED}Said there.{AWAITED}/exit"),
        ],
        false,
    );
    let rows = final_screen(&run.screens);
    let connection = rusqlite::Connection::open(install.database()).expect("open the store");
    let said_in = |words: &str| -> Vec<String> {
        let mut statement = connection
            .prepare("SELECT DISTINCT session_id FROM messages WHERE content LIKE ?1")
            .expect("prepare");
        statement
            .query_map([format!("%{words}%")], |row| row.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    };
    let original: String = connection
        .query_row(
            "SELECT id FROM sessions ORDER BY rowid LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("the session forked");
    let there = said_in("say it there");
    assert!(
        there.len() == 1 && there[0] != original,
        "the words opened a turn on the copy alone: {there:?} {rows:#?}"
    );
    assert_eq!(said_in("Said there."), there, "{rows:#?}");
    let left_waiting: i64 = connection
        .query_row("SELECT COUNT(*) FROM inbox_items", [], |row| row.get(0))
        .expect("count the inbox");
    assert_eq!(
        left_waiting, 0,
        "nothing was left for the session let go: {rows:#?}"
    );
    assert_eq!(run.exit, Some(0), "{rows:#?}");
}

/// `/compact` typed while a turn runs is refused, in a panel naming the command, and does not run
/// once the turn ends either: a `/compact` that ran after the turn it was typed during would act on
/// a conversation the user had not seen yet.
#[test]
fn a_compact_typed_during_a_turn_is_refused() {
    let install = screen_install("read", "", "");
    let compact = format!("{INTO_THE_TURN}/compact");
    let screens = run_screen(&install, SLOW_ANSWER, &["hi", &compact, "\x1b", "/exit"]);
    let refused = &screens[2];
    assert!(
        refused
            .iter()
            .any(|row| row == "  `/compact` cannot run while a turn is running"),
        "the refusal names the command: {refused:#?}"
    );
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row == "  done at last"),
        "the turn ended on its own: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains("Context compacted")),
        "nothing was compacted once the turn ended: {rows:#?}"
    );
}

/// `/status` typed while a turn runs is answered in its panel, the session serving it beside the
/// turn, and `/rewind` typed then is refused in a panel naming the command, as every command that
/// waits for the session to be idle is; the turn goes on to its end.
#[test]
fn a_status_typed_during_a_turn_is_answered_and_a_rewind_refused() {
    let install = screen_install("unrestricted", "", "");
    install.write_script(serde_json::json!([
        [
            {"type": "tool_use_start", "id": "w1", "name": "shell_execute"},
            {"type": "tool_use_end", "input": {"command": waits_a_minute_for("released")}},
            {"type": "message_end", "stop_reason": "tool_use"},
        ],
        [
            {"type": "text", "text": "done at last"},
            {"type": "message_end", "stop_reason": "end_turn"},
        ],
    ]));
    let screens = drive(&install, &[
        "hi",
        &format!("{AWAITED}shell_execute{AWAITED}/status"),
        &format!("{AWAITED}Profile:{AWAITED}\x1b"),
        &format!("{INTO_THE_TURN}/rewind"),
        &format!("{AWAITED}Esc to close{AWAITED}\x1b"),
        &format!("{INTO_THE_TURN}!touch released"),
        &format!("{AWAITED}done at last{AWAITED}/exit"),
    ]);
    let shown = screens
        .get(2)
        .unwrap_or_else(|| panic!("the status was never shown: {screens:#?}"));
    assert!(
        shown.iter().any(|row| row.starts_with("  Profile:"))
            && shown.last().map(String::as_str) == Some("  Esc to close"),
        "the status report is a panel: {shown:#?}"
    );
    let refused = screens
        .get(4)
        .unwrap_or_else(|| panic!("the rewind was never answered: {screens:#?}"));
    assert!(
        refused
            .iter()
            .any(|row| row == "  `/rewind` cannot run while a turn is running"),
        "the refusal names the command: {refused:#?}"
    );
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row == "  done at last"),
        "the turn ended on its own: {rows:#?}"
    );
}

/// A new session opens on the banner: the name beside the version and the build, on one line at
/// the top under a blank row. The first prompt takes it down.
#[test]
fn a_new_session_opens_on_the_banner() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &["hi", "/exit"]);
    let opening = &screens[0];
    // The binary under test is an unoptimized build from this checkout, so the build follows the
    // version; its commit is whatever the checkout is at.
    let version = format!("  Meka v{} (", env!("CARGO_PKG_VERSION"));
    assert!(
        opening[1].starts_with(&version) && opening[1].ends_with("debug)"),
        "{opening:#?}"
    );
    assert!(
        opening[0].is_empty() && opening[2].is_empty(),
        "one line, a blank row above it and nothing under it: {opening:#?}"
    );
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row == "▎ hi"),
        "the prompt is on the transcript: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains("  Meka v")),
        "the banner goes once the conversation starts: {rows:#?}"
    );
}

/// Once the answer has pushed the prompt off the top, the prompt's first line sticks there as a
/// bar; a click on it brings the prompt to the top of the view.
#[test]
fn the_prompt_that_scrolled_off_sticks_at_the_top_and_a_click_brings_it_back() {
    let paragraphs: String = (1..=60).map(|n| format!("line {n}\\n\\n")).collect();
    let script = format!(
        r#"[[{{"type":"text","text":"{paragraphs}"}},{{"type":"message_end","stop_reason":"end_turn"}}]]"#
    );
    let install = screen_install("read", "", "");
    let click = "\x1b[<0;3;1M\x1b[<0;3;1m";
    let screens = run_screen(&install, &script, &["hi", click, "/exit"]);
    let flowing = &screens[1];
    assert_eq!(
        flowing[0], "▎ hi",
        "the prompt sticks at the top: {flowing:#?}"
    );
    assert!(
        flowing.iter().any(|row| row == "  line 60"),
        "while the view is at the end: {flowing:#?}"
    );
    // The jump lands on the prompt itself: nothing stands above the first prompt once the
    // banner has gone with it, so there is no bar to leave a row for and the view is at its top.
    let jumped = &screens[2];
    assert_eq!(
        jumped[..2],
        [half_row_above().as_str(), "▎ hi"],
        "the prompt itself is at the top now, its padding row first: {jumped:#?}"
    );
    assert_eq!(
        jumped[4], "  line 1",
        "with its answer under it: {jumped:#?}"
    );
    assert!(
        !jumped.iter().any(|row| row == "  line 60"),
        "and the end is no longer in view: {jumped:#?}"
    );
}

/// With two prompts off the top, a click on the bar brings the second to the top and the first
/// takes the bar; a second click brings the first.
#[test]
fn clicking_the_bar_walks_back_one_prompt_at_a_time() {
    let paragraphs: String = (1..=40).map(|n| format!("line {n}\\n\\n")).collect();
    let round = format!(
        r#"[{{"type":"text","text":"{paragraphs}"}},{{"type":"message_end","stop_reason":"end_turn"}}]"#
    );
    let script = format!("[{round},{round}]");
    let install = screen_install("read", "", "");
    let click = "\x1b[<0;3;1M\x1b[<0;3;1m";
    // Ctrl+L after each click forces another frame, which is where a view anchored one row
    // off would slide.
    let screens = run_screen(&install, &script, &[
        "one", "two", click, "\x0c", click, "\x0c", "/exit",
    ]);
    let at_end = &screens[2];
    assert_eq!(at_end[0], "▎ two", "the last prompt sticks: {at_end:#?}");
    let first_jump = &screens[4];
    assert_eq!(
        first_jump[0], "▎ one",
        "the prompt before takes the bar: {first_jump:#?}"
    );
    assert_eq!(
        first_jump[1..3],
        [half_row_above().as_str(), "▎ two"],
        "with the last prompt under it: {first_jump:#?}"
    );
    let second_jump = &screens[6];
    assert_eq!(
        second_jump[..2],
        [half_row_above().as_str(), "▎ one"],
        "the first prompt is at the top, with nothing left to stick: {second_jump:#?}"
    );
    assert_eq!(second_jump[4], "  line 1", "{second_jump:#?}");
}

/// A drag over the transcript selects what it covers, and the release copies it to the
/// terminal's clipboard; a press and release in one place is still the click that toggles.
#[test]
fn a_drag_over_the_transcript_copies_what_it_covers() {
    let install = screen_install("read", "", "");
    install.write_script(TWO_TURNS);
    // SGR mouse: press at column 3 of row 5, drag to column 15, release there. The answer's row
    // is the fifth: the prompt's block of three rows, a blank, then `  First answer.`; the banner
    // went with the prompt.
    let drag = "\x1b[<0;3;5M\x1b[<32;9;5M\x1b[<32;15;5M\x1b[<0;15;5m";
    let run = drive_run(&install, &["hi", drag, "/exit"], false);
    assert_eq!(
        run.clipboard.as_deref(),
        Some("First answer."),
        "{:#?}",
        run.screens
    );
    let lit = &run.screens[2];
    let composer = lit
        .iter()
        .rposition(|row| *row == half_row_above())
        .unwrap_or_else(|| panic!("the composer's top row: {lit:#?}"));
    assert!(
        lit[composer - 1].ends_with("Copied 1 row"),
        "the row above the composer says what was copied: {lit:#?}"
    );
    assert!(
        lit.last()
            .is_some_and(|row| !row.contains("Copied") && row.contains("1.0M")),
        "the status row keeps its gauge: {lit:#?}"
    );
}

/// A drag over a code block copies its code as it was written: a line folded at the screen's
/// edge comes back as one line, its indentation is its own rather than the screen's margins, a
/// wide character is one character rather than one and the cell it covers, and the block's
/// shaded padding adds nothing.
#[test]
fn a_dragged_code_block_copies_as_it_was_written() {
    let install = screen_install("read", "", "");
    let line = format!("let total = {}1;", "1 + ".repeat(30));
    let answer = format!("Run:\n\n```js\n{line}\n  go(\"中文\")\n```\n");
    let script = serde_json::json!([[
        {"type": "text", "text": answer},
        {"type": "message_end", "stop_reason": "end_turn"}
    ]]);
    install.write_script(script.to_string());
    // The answer starts on the fifth row, under the prompt's block and a blank: `Run:`, a blank,
    // the shade's padding, the folded line on two rows, `go("中文")`, and the padding again on the
    // eleventh. The drag runs from its first column to the last column of the eleventh row.
    let drag = format!("\x1b[<0;1;5M\x1b[<32;50;8M\x1b[<32;{COLUMNS};11M\x1b[<0;{COLUMNS};11m");
    let run = drive_run(&install, &["hi", &drag, "/exit"], false);
    assert_eq!(
        run.clipboard.as_deref(),
        Some(format!("Run:\n\n{line}\n  go(\"中文\")").as_str()),
        "{:#?}",
        run.screens
    );
}

/// The recall search takes the place of the composer's text inside its block, so the composer
/// keeps its height and the transcript above it does not move.
#[test]
fn the_recall_search_keeps_the_composer_s_height() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &["hi", "\x12", "\x1b", "/exit"]);
    let (idle, searching) = (&screens[1], &screens[2]);
    // The composer's text row, above its bottom padding row and the status row.
    let field = idle.len() - 3;
    assert!(
        searching[field].starts_with("▎ (reverse-i-search)"),
        "the search line takes the text's row: {searching:#?}"
    );
    assert_eq!(
        idle[..field],
        searching[..field],
        "the transcript stays where it was"
    );
}

/// `/log` shows what was logged at every level, debug lines included, where the transcript shows
/// only what `-v` allows.
#[test]
fn the_log_panel_keeps_what_the_transcript_does_not_show() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &["\x1b[Z", "/log", "\x1b", "/exit"]);
    let open = &screens[2];
    assert!(
        open.iter()
            .any(|row| row.contains("DEBUG") && row.contains("permission cycled to read")),
        "the debug line is in the pane: {open:#?}"
    );
    let rows = final_screen(&screens);
    assert!(
        !rows.iter().any(|row| row.contains("permission cycled")),
        "and not on the transcript: {rows:#?}"
    );
}

/// A `/mcp login` declined at its form says how the login ended as its reply, and a reconnect
/// refused says why as its own: the door that answered neither warns of it beside the reply.
#[test]
fn a_declined_login_and_a_refused_reconnect_are_not_warned_of_by_their_doors() {
    // Every request is refused, so the login's metadata falls back to the server's own address,
    // which is all the form needs to be put.
    let port = support::spawn_http_listener(|_request| {
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string()
    });
    let install = screen_install(
        "read",
        "",
        &format!(
            "\n[[mcp.servers]]\nname = \"remote\"\ntransport = \"http\"\nurl = \
             \"http://127.0.0.1:{port}/mcp\"\n\n[mcp.servers.auth]\ntype = \"oauth\"\n\
             client_id = \"meka-test\"\n\n[[mcp.servers]]\nname = \"off\"\ntransport = \
             \"stdio\"\ncommand = \"true\"\ndisabled = true\n"
        ),
    );
    let screens = run_screen(&install, TWO_TURNS, &[
        "/mcp login remote",
        &format!("{AWAITED}• MCP server 'remote':{AWAITED}\x1b"),
        &format!("{AWAITED}login was declined{AWAITED}\x1b"),
        "/mcp reconnect off",
        &format!("{AWAITED}is disabled in config{AWAITED}\x1b"),
        "/exit",
    ]);
    assert!(
        screens[2]
            .iter()
            .any(|row| row.contains("OAuth callback failed: the login was declined")),
        "the login's reply: {:#?}",
        screens[2]
    );
    let rows = final_screen(&screens);
    for warned in [
        "the login for MCP server 'remote' failed",
        "failed to reconnect MCP server 'off'",
    ] {
        assert!(
            !rows
                .iter()
                .any(|row| row.to_lowercase().contains(&warned.to_lowercase())),
            "no row says {warned:?}: {rows:#?}"
        );
    }
}

/// `/mcp` is a picker of the configured servers with their state, and Enter offers what can be
/// done with the picked one.
#[test]
fn the_mcp_picker_offers_the_server_s_actions() {
    let install = screen_install(
        "read",
        "",
        "\n[[mcp.servers]]\nname = \"demo\"\ntransport = \"stdio\"\ncommand = \"true\"\n",
    );
    let screens = run_screen(&install, TWO_TURNS, &["/mcp", "\r", "\x1b", "/exit"]);
    let picker = &screens[1];
    assert!(
        picker.iter().any(|row| row.starts_with("  demo  ")),
        "the server with its state: {picker:#?}"
    );
    let actions = &screens[2];
    assert!(
        actions.iter().any(|row| row == "demo")
            && actions.iter().any(|row| row.starts_with("  Reconnect"))
            && actions.iter().any(|row| row.starts_with("  Logout")),
        "the verbs under the server's name: {actions:#?}"
    );
}

/// Typing `/` opens the command list and Enter runs the pick, so `/he` and Enter is `/help`.
#[test]
fn the_command_list_opens_as_a_slash_is_typed_and_enter_runs_the_pick() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &["/he", "\x1b", "/exit"]);
    let shown = &screens[1];
    assert!(
        shown.iter().any(|row| row == "  Commands:"),
        "the help panel opened for the picked command: {shown:#?}"
    );
}

/// `/status` opens a panel in place of the composer, under no heading since the user typed the
/// command, the session's id first, and Esc closes it without a trace on the transcript: the
/// command is not echoed and its answer is not kept.
#[test]
fn a_status_panel_opens_under_the_transcript_and_leaves_no_row() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &["hi", "/status", "\x1b", "/exit"]);
    let open = &screens[2];
    assert_eq!(
        open.last().map(String::as_str),
        Some("  Esc to close"),
        "the panel's footer takes the status row's place: {open:#?}"
    );
    assert!(
        !open.iter().any(|row| row == "/status"),
        "no heading repeats the command: {open:#?}"
    );
    assert!(
        open.iter().any(|row| row.starts_with("  Profile:")),
        "the status report is its body, at the panel's edge: {open:#?}"
    );
    let id = session_column(&install, "id");
    assert!(
        open.iter().any(|row| {
            row.strip_prefix("  Session:")
                .is_some_and(|rest| rest.trim() == id)
        }),
        "the report names the session by its id: {open:#?}"
    );
    let rows = final_screen(&screens);
    assert!(
        !rows
            .iter()
            .any(|row| row.contains("/status") || row.contains("Profile:")),
        "nothing of it stays on the transcript: {rows:#?}"
    );
    assert!(
        rows.last().is_some_and(|row| row.starts_with("  read · ")),
        "the composer and the status row are back: {rows:#?}"
    );
}

/// A bare `/permission` is a picker over the enabled levels, the cursor on the current one; Down
/// and Enter move the session to the next, and the status row says so.
#[test]
fn the_permission_picker_sets_the_level() {
    let install = Install::new();
    install.write_config(
        "default_profile = \"default\"\n\n\
         [permissions]\ndefault = \"read\"\nenabled = [\"read\", \"workspace\"]\n\n\
         [accounts.default]\nbackend = \"openai-chat-completions\"\n\
         base_url = \"http://127.0.0.1:9/\"\n\n\
         [profiles.default]\naccount = \"default\"\nmodel = \"mock-model\"\n",
    );
    let screens = run_screen(&install, TWO_TURNS, &["/permission", "\x1b[B", "/exit"]);
    let picker = &screens[1];
    assert!(
        picker.iter().any(|row| row == "  read") && picker.iter().any(|row| row == "  workspace"),
        "the picker lists the enabled levels with the cursor on the current one: {picker:#?}"
    );
    let rows = final_screen(&screens);
    assert!(
        rows.iter()
            .any(|row| row == "• Permission level set to: workspace"),
        "the pick is one row on the transcript: {rows:#?}"
    );
    assert!(
        rows.last()
            .is_some_and(|row| row.starts_with("  workspace · ")),
        "and the status row names the new level: {rows:#?}"
    );
}

/// `/skill` is a picker of the installed skills by name and description, and Enter runs the
/// picked one: the turn it starts is answered on the transcript.
#[test]
fn the_skill_picker_runs_the_picked_skill() {
    let install = screen_install("read", "", "");
    let skills = install.config_dir().join("skills");
    std::fs::create_dir_all(skills.join("rustbugs")).expect("skill dir");
    std::fs::write(
        skills.join("rustbugs").join("SKILL.md"),
        "---\nname: rustbugs\ndescription: Finds bugs in Rust\n---\nLook for bugs.\n",
    )
    .expect("seed the skill");
    let screens = run_screen(&install, TWO_TURNS, &["/skill", "\r", "/exit"]);
    let picker = &screens[1];
    assert!(
        picker
            .iter()
            .any(|row| row == "  rustbugs  Finds bugs in Rust"),
        "the picker lists the skill by name and description: {picker:#?}"
    );
    assert!(
        !picker.iter().any(|row| row == "/skill"),
        "no heading repeats the command: {picker:#?}"
    );
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row == "  First answer."),
        "the picked skill ran as a turn: {rows:#?}"
    );
}

/// One wheel event moves the transcript one row, since the terminal decides how many events a
/// notch sends, and `display.wheel_rows` moves it more for a terminal that sends one.
#[test]
fn a_wheel_event_moves_the_transcript_the_rows_it_is_set_to() {
    let long: String = (1..=60)
        .map(|n| format!("line {n}\\n\\n"))
        .collect::<String>();
    let script = format!(
        r#"[[{{"type":"text","text":"{long}"}},{{"type":"message_end","stop_reason":"end_turn"}}]]"#
    );
    // SGR mouse: the wheel turned up once, over the transcript.
    let wheel_up = "\x1b[<64;10;5M";
    for (display, rows) in [("", 1), ("wheel_rows = 3", 3)] {
        let install = screen_install("read", display, "");
        let screens = run_screen(&install, &script, &["hi", wheel_up, "/exit"]);
        let row_of = |screen: &[String]| {
            screen
                .iter()
                .position(|row| row == "  line 55")
                .unwrap_or_else(|| panic!("line 55 is in view: {screen:#?}"))
        };
        assert_eq!(
            row_of(&screens[2]) - row_of(&screens[1]),
            rows,
            "{display:?}: {:#?}",
            screens[2]
        );
    }
}

/// Scrolling up shows the way back in the gap above the composer, and Esc takes it.
#[test]
fn scrolling_up_shows_the_pill_and_esc_returns_to_the_bottom() {
    let long: String = (1..=60)
        .map(|n| format!("line {n}\\n\\n"))
        .collect::<String>();
    let script = format!(
        r#"[[{{"type":"text","text":"{long}"}},{{"type":"message_end","stop_reason":"end_turn"}}]]"#
    );
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, &script, &["hi", "\x1b[5~", "\x1b", "/exit"]);
    let scrolled = &screens[2];
    let pill = scrolled
        .iter()
        .position(|row| row.contains("↓ back to bottom"))
        .unwrap_or_else(|| panic!("the pill is shown while scrolled up: {scrolled:#?}"));
    assert!(
        scrolled[pill + 1] == half_row_above() && scrolled[pill + 2].starts_with('▎'),
        "it sits in the gap right above the composer and its padding row: {scrolled:#?}"
    );
    assert!(
        !scrolled.iter().any(|row| row.contains("line 60")),
        "the bottom is out of view: {scrolled:#?}"
    );
    let rows = final_screen(&screens);
    assert!(
        !rows.iter().any(|row| row.contains("↓ back to bottom")),
        "Esc returned to the bottom and the pill is gone: {rows:#?}"
    );
    assert!(
        rows.iter().any(|row| row == "  line 60"),
        "the end of the answer is back in view: {rows:#?}"
    );
}

/// At the default half padding the pill stands on the composer's block: the cells under it are
/// the block's gray whole, where the rest of that row leaves its upper half to the terminal, and
/// a click on them is a click on the pill. A whole padding row is the block's alone: the pill
/// puts nothing on it, and a click there is the composer's.
#[test]
fn the_pill_stands_on_a_half_padding_row() {
    const GRAY: vt100::Color = vt100::Color::Idx(234);
    // The composer's top padding row, counted from 1 as a mouse report counts: the status row is
    // the screen's last, and the bottom padding and the row of text stand over it.
    const PADDING_ROW: u16 = ROWS - 3;
    let long: String = (1..=60)
        .map(|n| format!("line {n}\\n\\n"))
        .collect::<String>();
    let script = format!(
        r#"[[{{"type":"text","text":"{long}"}},{{"type":"message_end","stop_reason":"end_turn"}}]]"#
    );
    let page_up = format!("\x1b[5~{KEYS_ONLY}");
    // A press and its release on the padding row, at the middle of the screen, where the pill is.
    let click = format!(
        "\x1b[<0;{column};{PADDING_ROW}M\x1b[<0;{column};{PADDING_ROW}m{KEYS_ONLY}",
        column = COLUMNS / 2
    );
    for (display, footed) in [("", true), ("prompt_padding = \"full\"", false)] {
        let install = screen_install("read", display, "");
        install.write_script(&script);
        let run = drive_run(&install, &["hi", &page_up, &click, "/exit"], false);
        let scrolled = &run.screens[2];
        let pill_row = scrolled
            .iter()
            .position(|row| row.contains("↓ back to bottom"))
            .unwrap_or_else(|| panic!("the pill is shown while scrolled up: {scrolled:#?}"));
        assert_eq!(
            pill_row + 2,
            usize::from(PADDING_ROW),
            "{display:?}: the padding row is the one under the pill: {scrolled:#?}"
        );
        // The pill is its words and a cell of its gray on each side of them.
        let first = scrolled[pill_row]
            .chars()
            .position(|character| character == '↓')
            .expect("the pill's arrow")
            - 1;
        let past = first + "↓ back to bottom".chars().count() + 2;
        let cell = |column: usize| {
            run.terminals[2]
                .cell(
                    PADDING_ROW - 1,
                    u16::try_from(column).expect("a column of the screen"),
                )
                .expect("a cell of the screen")
        };
        let after_the_click = &run.screens[3];
        let pill_stands = after_the_click
            .iter()
            .any(|row| row.contains("↓ back to bottom"));
        if footed {
            assert_eq!(
                scrolled[pill_row + 1],
                half_row_above(),
                "the padding row is half a row of the block: {scrolled:#?}"
            );
            for column in first..past {
                assert_eq!(
                    (cell(column).fgcolor(), cell(column).bgcolor()),
                    (GRAY, GRAY),
                    "column {column}, under the pill, is the block's gray whole"
                );
            }
            for column in [first - 1, past] {
                assert_eq!(
                    (cell(column).fgcolor(), cell(column).bgcolor()),
                    (GRAY, vt100::Color::Default),
                    "column {column}, beside the pill, leaves its upper half to the terminal"
                );
            }
            assert!(
                !pill_stands && after_the_click.iter().any(|row| row == "  line 60"),
                "a click under the pill's words went back to the bottom: {after_the_click:#?}"
            );
        } else {
            assert_eq!(
                scrolled[pill_row + 1],
                "▎",
                "a whole padding row carries nothing of the pill: {scrolled:#?}"
            );
            assert!(
                pill_stands,
                "a click on a whole padding row is the composer's: {after_the_click:#?}"
            );
        }
    }
}

/// A resumed session opens on the end of its log and reads the rest as the view scrolls up: the
/// first page is on screen at once, the top of it brings the page above in without moving what
/// is shown, and Ctrl+End returns to the end with this run's rows after it.
#[test]
fn history_loads_as_the_view_scrolls_up() {
    let install = screen_install("read", "show_session_id_on_resume = true", "");
    let first = run_screen(&install, TWO_TURNS, &["first", "/exit"]);
    assert!(
        final_screen(&first)
            .iter()
            .any(|row| row == "  First answer."),
        "the session has a turn to resume"
    );
    // Rows past one page, written as the store would have written them, so the resume has a
    // page above the one it opens on.
    let connection = rusqlite::Connection::open(install.database()).expect("open the store");
    let session_id: String = connection
        .query_row("SELECT id FROM sessions LIMIT 1", [], |row| row.get(0))
        .expect("the session");
    for n in 1..=250 {
        connection
            .execute(
                "INSERT INTO messages (session_id, kind, content, created_at) \
                 VALUES (?1, 'assistant', ?2, ?3)",
                rusqlite::params![
                    session_id,
                    format!("seeded {n}"),
                    chrono::Utc::now().to_rfc3339()
                ],
            )
            .expect("a seeded row");
    }
    drop(connection);
    let resumed = run_screen(&install, TWO_TURNS, &[
        "\x1b[1;5H",
        "\x1b[1;5H",
        "\x1b[1;5F",
        "/exit",
    ]);
    let opened = &resumed[0];
    assert!(
        opened.iter().any(|row| row == "  seeded 250")
            && opened
                .iter()
                .any(|row| row.starts_with("• Resuming session ")),
        "the end of the log, then this run's banner: {opened:#?}"
    );
    assert!(
        !opened.iter().any(|row| row == "▎ first"),
        "the first turn is a page away: {opened:#?}"
    );
    let top = &resumed[1];
    assert_eq!(
        top.first().map(String::as_str),
        Some("▎ first"),
        "Ctrl+Home reaches the top of the page the screen opened on, the page read above it \
         puts the first prompt above the view, and the bar shows it: {top:#?}"
    );
    assert_eq!(
        top.get(2).map(String::as_str),
        Some("  seeded 52"),
        "and the row the view opened on holds its place under the bar: {top:#?}"
    );
    let older = &resumed[2];
    assert_eq!(
        older.get(..2),
        Some(&[half_row_above(), "▎ first".to_string()][..]),
        "Ctrl+Home again reaches the first turn, its padding row first: {older:#?}"
    );
    let rows = final_screen(&resumed);
    assert!(
        rows.iter().any(|row| row == "  seeded 250")
            && !rows.iter().any(|row| row.contains("↓ back to bottom")),
        "Ctrl+End is the end of the log again: {rows:#?}"
    );
}

/// A pipe on stdin or stdout is refused with the door a script should use.
#[test]
fn a_run_without_a_terminal_is_refused_and_names_oneshot() {
    let install = screen_install("read", "", "");
    install.write_script(TWO_TURNS);
    let output = install
        .meka(&[])
        .current_dir(install.work_dir())
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run Meka");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("needs a terminal") && stderr.contains("--oneshot"),
        "{stderr}"
    );
}

/// A code row wider than the screen folds at the edge of its shade, the way the terminal folds a
/// one-shot's output, rather than being clipped there with its tail unreachable: every character
/// of a fenced block is on screen, and a row's indentation stays on its first row.
#[test]
fn a_code_row_wider_than_the_screen_folds_at_the_edge() {
    let install = screen_install("read", "", "");
    let token = format!("{}TAIL_OF_THE_ROW", "x".repeat(60));
    let script = format!(
        r#"[[{{"type":"text","text":"Run this:\n\n```bash\nkubectl oidc-login setup \\\n    --oidc-issuer-url=https://example.invalid/sso/oidc/{token} \\\n    --oidc-extra-scope=email\n\tindented\n```\n"}},{{"type":"message_end","stop_reason":"end_turn"}}]]"#
    );
    let screens = run_screen(&install, &script, &["hi", "/exit"]);
    let rows = final_screen(&screens);
    let head = rows
        .iter()
        .position(|row| row.starts_with("       --oidc-issuer-url=https://example.invalid/"))
        .unwrap_or_else(|| panic!("the long row starts where its indentation puts it: {rows:#?}"));
    assert_eq!(
        rows[head].chars().count(),
        usize::from(COLUMNS) - 2,
        "the first row is full to the shade's margin, the shade a column short of the screen's \
         edge: {rows:#?}"
    );
    assert!(
        rows[head + 1].starts_with("   x") && rows[head + 1].contains("TAIL_OF_THE_ROW \\"),
        "the rest of the row follows on the next row, at the code's edge: {rows:#?}"
    );
    assert_eq!(
        rows.get(head + 2).map(String::as_str),
        Some("       --oidc-extra-scope=email"),
        "the next code line keeps its own indentation: {rows:#?}"
    );
    assert_eq!(
        rows.get(head + 3).map(String::as_str),
        Some("       indented"),
        "a tab is drawn as columns, not dropped: {rows:#?}"
    );
}

/// A command a scripted call runs that returns once `file` exists in its directory, or after a
/// minute whatever happened, so a run that never writes the file leaves nothing behind.
fn waits_a_minute_for(file: &str) -> String {
    format!("i=0; while [ ! -e {file} ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done")
}

/// `screen` is a panel open in the composer's place whose body has a row reading `body`.
fn assert_panel_says(screen: &[String], body: &str) {
    assert!(
        screen.iter().any(|row| row.trim() == body)
            && screen.last().map(String::as_str) == Some("  Esc to close"),
        "a panel saying {body:?}: {screen:#?}"
    );
}

/// The one value of `column` the store's sessions hold.
fn session_column(install: &Install, column: &str) -> String {
    rusqlite::Connection::open(install.database())
        .expect("open the store")
        .query_row(&format!("SELECT {column} FROM sessions"), [], |row| {
            row.get(0)
        })
        .unwrap_or_else(|error| panic!("the session's {column}: {error}"))
}

/// `/import <file>` reads the archive from the session's working directory and says how many
/// sessions it wrote and how to resume the root; a file that is not there is refused in a panel.
/// The screen stays where it was, and the imported session is there to resume.
#[test]
fn an_archive_is_imported_from_the_session_s_directory_and_a_bad_path_is_refused() {
    let source = screen_install("read", "", "");
    run_screen(&source, TWO_TURNS, &["ARCHIVED_PROMPT", "/exit"]);
    let install = screen_install("read", "", "");
    let archives = install.work_dir().join("archives");
    std::fs::create_dir_all(&archives).expect("a directory for the archive");
    // As the screen says it: the OS's own spelling of the directory, which on macOS resolves the
    // temporary directory's symlink into `/private`.
    let archives = std::fs::canonicalize(&archives).expect("its canonical spelling");
    let archive = archives.join("archive.json");
    let exported = source
        .meka(&[
            "session",
            "export",
            &session_column(&source, "id"),
            "--format",
            "json",
            "-o",
            archive.to_str().expect("a path"),
        ])
        .status()
        .expect("meka session export");
    assert!(exported.success(), "the archive is exported");
    let screens = run_screen(&install, TWO_TURNS, &[
        "/cd archives",
        "/import missing.json",
        "\x1b",
        "/import archive.json",
        "/session",
        "\r",
        "/exit",
    ]);
    // The refusal wraps, and a long path in the middle of itself, so it is read across its rows
    // with the spaces left out.
    let unspaced = |text: &str| text.split_whitespace().collect::<String>();
    assert!(
        unspaced(&screens[2].concat()).contains(&unspaced(&format!(
            "Failed to read '{}': No such file or directory",
            archives.join("missing.json").display()
        ))) && screens[2].last().map(String::as_str) == Some("  Esc to close"),
        "the path is read from the session's directory and refused in a panel: {:#?}",
        screens[2]
    );
    let imported = &screens[4];
    assert!(
        imported.iter().any(|row| {
            row.strip_prefix("• Imported 1 session(s); resume the root, ")
                .and_then(|rest| rest.strip_suffix(", from `/session`"))
                .is_some_and(|id| id.len() == 36)
        }),
        "the import says what it wrote and how to resume it: {imported:#?}"
    );
    assert!(
        !imported.iter().any(|row| row.contains("ARCHIVED_PROMPT")),
        "the screen stays on its session: {imported:#?}"
    );
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row.contains("ARCHIVED_PROMPT"))
            && rows.iter().any(|row| row.contains("First answer.")),
        "the imported session is resumed: {rows:#?}"
    );
}

/// `/profile <name>` moves the session onto the profile, the status row and the session's row
/// with it; a name no profile has is refused in a panel and moves nothing.
#[test]
fn a_profile_switch_moves_the_session_and_an_unknown_name_is_refused() {
    let install = screen_install(
        "read",
        "",
        "\n[profiles.other]\naccount = \"default\"\nmodel = \"other-model\"\n",
    );
    let screens = run_screen(&install, TWO_TURNS, &[
        "hi",
        "/profile other",
        "/profile nosuch",
        "\x1b",
        "/exit",
    ]);
    let switched = &screens[2];
    assert!(
        switched.iter().any(|row| row == "• Profile set to: other")
            && switched
                .last()
                .is_some_and(|row| row.starts_with("  read · other · ")),
        "the switch is said and the status row names the profile: {switched:#?}"
    );
    assert_panel_says(
        &screens[3],
        "No profile named 'nosuch' (configured: default, other)",
    );
    let rows = final_screen(&screens);
    assert!(
        rows.last()
            .is_some_and(|row| row.starts_with("  read · other · "))
            && !rows.iter().any(|row| row.contains("nosuch")),
        "the refusal moved nothing and left no row: {rows:#?}"
    );
    assert_eq!(session_column(&install, "profile"), "other");
}

/// `/project open <name>` puts the session on a project the store has, `/project close` takes it
/// off, each said in a row and shown on the status row; a project the store does not have is
/// refused in a panel.
#[test]
fn a_project_is_opened_and_closed_and_an_unknown_one_is_refused() {
    let install = screen_install("read", "", "");
    let added = install
        .meka(&["project", "add", "garden"])
        .current_dir(install.work_dir())
        .status()
        .expect("meka project add");
    assert!(added.success(), "the project is added");
    let screens = run_screen(&install, TWO_TURNS, &[
        "hi",
        "/project open garden",
        "/project open nosuch",
        "\x1b",
        "/project close",
        "/exit",
    ]);
    let opened = &screens[2];
    assert!(
        opened.iter().any(|row| row == "• Project set to: garden")
            && opened.last().is_some_and(|row| row.contains("garden")),
        "the move is said and the status row names the project: {opened:#?}"
    );
    assert_panel_says(
        &screens[3],
        "No project named 'nosuch' (configured: garden)",
    );
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row == "• Project set to: none")
            && rows.last().is_some_and(|row| !row.contains("garden")),
        "the close is said and the status row names no project: {rows:#?}"
    );
}

/// `/permission <level>` says the level in a row and Shift+Tab says nothing, the status row naming
/// the level either way, and each lands on the session's row, which a resume opens at.
#[test]
fn a_level_set_by_name_or_by_shift_tab_lands_on_the_session_s_row() {
    let install = Install::new();
    install.write_config(
        "default_profile = \"default\"\n\n\
         [permissions]\ndefault = \"read\"\nenabled = [\"read\", \"workspace\"]\n\n\
         [accounts.default]\nbackend = \"openai-chat-completions\"\n\
         base_url = \"http://127.0.0.1:9/\"\n\n\
         [profiles.default]\naccount = \"default\"\nmodel = \"mock-model\"\n",
    );
    let named = run_screen(&install, TWO_TURNS, &[
        "hi",
        "/permission workspace",
        "/exit",
    ]);
    let rows = final_screen(&named);
    assert!(
        rows.iter()
            .any(|row| row == "• Permission level set to: workspace")
            && rows
                .last()
                .is_some_and(|row| row.starts_with("  workspace · ")),
        "the level is said and the status row names it: {rows:#?}"
    );
    assert_eq!(session_column(&install, "permission"), "workspace");
    let cycled = drive(&install, &["\x1b[Z", "/exit"]);
    assert!(
        cycled[0]
            .last()
            .is_some_and(|row| row.starts_with("  workspace · ")),
        "the resume opens at the row's level: {:#?}",
        cycled[0]
    );
    let rows = final_screen(&cycled);
    assert!(
        rows.last().is_some_and(|row| row.starts_with("  read · "))
            && !rows
                .iter()
                .any(|row| row.contains("Permission level set to: read")),
        "Shift+Tab moves the status row and says nothing on the transcript: {rows:#?}"
    );
    assert_eq!(session_column(&install, "permission"), "read");
}

/// `/task show <prefix>` shows a running task, `/task cancel <prefix>` stops it and says so,
/// `/task cancel --all` with nothing left running and a prefix no task has are refused in panels.
/// The task's id is made up by the tool, so the commands that name it are typed in a second pump
/// of the same screen once the store has said it.
#[test]
fn the_task_commands_show_and_cancel_by_prefix_and_refuse_what_is_not_there() {
    let install = screen_install("unrestricted", "", "\n[background]\nenabled = true\n");
    install.write_script(serde_json::json!([
        [
            {"type": "tool_use_start", "id": "t1", "name": "shell_execute"},
            {"type": "tool_use_end", "input": {
                "command": waits_a_minute_for("never"),
                "background": true,
                "timeout_ms": 600_000,
            }},
            {"type": "message_end", "stop_reason": "tool_use"},
        ],
        [
            {"type": "text", "text": "Started it."},
            {"type": "message_end", "stop_reason": "end_turn"},
        ],
    ]));
    let (pid, master) = spawn_screen(&install, false);
    let started = format!("{AWAITED}Started it.{AWAITED}{KEYS_ONLY}");
    pump(master, &["start it", &started], false, COLUMNS);
    let task = rusqlite::Connection::open(install.database())
        .and_then(|connection| {
            connection.query_row("SELECT id FROM background_tasks", [], |row| {
                row.get::<_, String>(0)
            })
        })
        .ok();
    let Some(task) = task else {
        let exit = reap(pid, Some((master, "/exit\r")));
        panic!("no task was started; the screen exited {exit:?}");
    };
    let prefix = &task[..8];
    // A fresh emulator sees only the cells that change: Ctrl+L has the screen write every one
    // again, and the commands wait for the redrawn screen.
    let show = format!("{AWAITED}Started it.{AWAITED}/task show {prefix}");
    let cancel = format!("/task cancel {prefix}");
    let capture = KEYS_ONLY.to_string();
    let screens = pump_again(master, &[
        "\x0c",
        &show,
        "\x1b",
        &cancel,
        "/task cancel --all",
        "\x1b",
        "/task cancel zzzzzzzz",
        "\x1b",
        &capture,
    ])
    .screens;
    let exit = reap(pid, Some((master, "/exit\r")));
    let shown = &screens[2];
    assert!(
        shown
            .iter()
            .any(|row| row.split_whitespace().eq(["id:", task.as_str()]))
            && shown
                .iter()
                .any(|row| row.split_whitespace().eq(["status:", "running"]))
            && shown.last().map(String::as_str) == Some("  Esc to close"),
        "the task is shown in a panel: {shown:#?}"
    );
    assert!(
        screens[4]
            .iter()
            .any(|row| row == "• Canceling 1 background task"),
        "the cancel is said: {:#?}",
        screens[4]
    );
    assert_panel_says(&screens[5], "No running background tasks");
    assert_panel_says(&screens[7], "No background task matching 'zzzzzzzz'");
    let status: String = rusqlite::Connection::open(install.database())
        .expect("open the store")
        .query_row("SELECT status FROM background_tasks", [], |row| row.get(0))
        .expect("the task's row");
    assert_eq!(status, "canceled");
    assert_eq!(exit, Some(0), "{screens:#?}");
}

/// `/schedule` is a picker of the session's schedules whose pick shows one, `/schedule cancel
/// <prefix>` cancels it and says so, and an id no schedule has is refused in a panel. The id is
/// the tool's, so the commands that name it are typed in a second pump of the same screen.
#[test]
fn the_schedule_commands_pick_show_and_cancel_and_refuse_an_unknown_id() {
    let install = screen_install("read", "", "");
    install.write_script(
        r#"[
 [{"type":"tool_use_start","id":"t1","name":"schedule_create"},
  {"type":"tool_use_end","input":{"prompt":"SCHEDULE_MARKER","every":"1h"}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"Scheduled."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#,
    );
    let (pid, master) = spawn_screen(&install, false);
    let listed = format!("{AWAITED}Scheduled.{AWAITED}/schedule");
    let capture = KEYS_ONLY.to_string();
    let picked = pump(
        master,
        &["remind me", &listed, "\r", "\x1b", &capture],
        false,
        COLUMNS,
    )
    .screens;
    let schedule = rusqlite::Connection::open(install.database())
        .and_then(|connection| {
            connection.query_row("SELECT id FROM schedules", [], |row| {
                row.get::<_, String>(0)
            })
        })
        .ok();
    let Some(schedule) = schedule else {
        let exit = reap(pid, Some((master, "/exit\r")));
        panic!("no schedule was created; the screen exited {exit:?}: {picked:#?}");
    };
    let prefix = &schedule[..8];
    let cancel = format!("{AWAITED}Scheduled.{AWAITED}/schedule cancel {prefix}");
    let screens = pump_again(master, &[
        "\x0c",
        &cancel,
        "/schedule cancel zzzzzzzz",
        "\x1b",
        "/schedule",
        "\x1b",
        &capture,
    ])
    .screens;
    let exit = reap(pid, Some((master, "/exit\r")));
    let picker = &picked[2];
    assert!(
        picker
            .iter()
            .any(|row| row.starts_with(&format!("  {}", &schedule[..4]))
                && row.contains("SCHEDULE_MARKER")),
        "the picker lists the schedule by its id and prompt: {picker:#?}"
    );
    let shown = &picked[3];
    assert!(
        shown.iter().any(|row| row.contains(&schedule))
            && shown.iter().any(|row| row.contains("SCHEDULE_MARKER"))
            && shown.last().map(String::as_str) == Some("  Esc to close"),
        "the pick shows the schedule in a panel: {shown:#?}"
    );
    assert!(
        screens[2]
            .iter()
            .any(|row| row == &format!("• Canceled schedule {prefix}")),
        "the cancel is said: {:#?}",
        screens[2]
    );
    assert_panel_says(&screens[3], "No schedule matching 'zzzzzzzz'");
    assert_panel_says(&screens[5], "No schedules");
    assert_eq!(exit, Some(0), "{screens:#?}");
}

/// `/memory <name>` for a name no memory has is refused in a panel that leaves no row.
#[test]
fn an_unknown_memory_name_is_refused_in_a_panel() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &["/memory nosuch", "\x1b", "/exit"]);
    assert_panel_says(&screens[1], "No memory named 'nosuch'");
    let rows = final_screen(&screens);
    assert!(!rows.iter().any(|row| row.contains("nosuch")), "{rows:#?}");
}

/// `/export` writes the session as Markdown into the directory Meka was started in and says
/// where; the file is the one `meka session export` writes for the session.
#[test]
fn export_writes_the_file_session_export_writes() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &["hi", "again", "/export", "/exit"]);
    let session = session_column(&install, "id");
    let name = format!("session-{session}.md");
    // As the screen says it: the OS's own spelling of the directory, which on macOS resolves the
    // temporary directory's symlink into `/private`.
    let written = std::fs::canonicalize(install.work_dir())
        .expect("its canonical spelling")
        .join(&name);
    let rows = final_screen(&screens);
    // The row wraps, so it is read across its rows with the spaces left out.
    let unspaced = |text: &str| text.split_whitespace().collect::<String>();
    assert!(
        unspaced(&rows.concat()).contains(&unspaced(&format!(
            "• Exported session to {}",
            written.display()
        ))),
        "the row says where the file is: {rows:#?}"
    );
    let elsewhere = install.root().join("exported");
    std::fs::create_dir_all(&elsewhere).expect("a directory for the command's file");
    let status = install
        .meka(&["session", "export", &session])
        .current_dir(&elsewhere)
        .status()
        .expect("meka session export");
    assert!(status.success(), "the command exports the session");
    let by_screen = std::fs::read(&written).expect("the screen's file");
    let by_command = std::fs::read(elsewhere.join(&name)).expect("the command's file");
    assert!(
        by_screen == by_command,
        "the two files are byte for byte one:\n{}\n---\n{}",
        String::from_utf8_lossy(&by_screen),
        String::from_utf8_lossy(&by_command)
    );
}

/// `/status` on a resumed session counts the turn and the compaction its record holds.
#[test]
fn status_on_a_resumed_session_counts_its_compaction() {
    let install = screen_install("read", "", "\n[session]\ncompact_checkpoint = false\n");
    install.write_script(
        r#"[
 [{"type":"text","text":"First answer."},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"text","text":"The person said hi."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#,
    );
    let first = drive(&install, &["hi", "/compact", "/exit"]);
    assert!(
        final_screen(&first)
            .iter()
            .any(|row| row.contains("Context compacted")),
        "the session is compacted before it is resumed: {first:#?}"
    );
    let resumed = drive(&install, &["/status", "\x1b", "/exit"]);
    let status = &resumed[1];
    let field = |name: &str| -> Option<String> {
        status
            .iter()
            .find_map(|row| row.trim().strip_prefix(&format!("{name}:")))
            .map(|value| value.trim().to_string())
    };
    assert_eq!(field("Compactions").as_deref(), Some("1"), "{status:#?}");
    assert_eq!(field("Turns").as_deref(), Some("1"), "{status:#?}");
}

/// `/usage` on a backend that reports no account usage says so in a panel that leaves no row.
#[test]
fn usage_on_a_backend_with_none_says_so_in_a_panel() {
    let install = screen_install("read", "", "");
    let screens = run_screen(&install, TWO_TURNS, &["/usage", "\x1b", "/exit"]);
    assert_panel_says(
        &screens[1],
        "Account usage is not available for this backend",
    );
    let rows = final_screen(&screens);
    assert!(
        !rows.iter().any(|row| row.contains("Account usage")),
        "{rows:#?}"
    );
}

/// What a test's MCP server wrapper started, by the pids it wrote and by the test's own path in
/// their command lines, stopped when the test ends whatever came of it.
struct StopsTheServer {
    pids: std::path::PathBuf,
    marker: String,
}

impl Drop for StopsTheServer {
    fn drop(&mut self) {
        // Only what still carries the marker: a pid the system has handed on since is left alone.
        let running = processes_running(&self.marker);
        let written = std::fs::read_to_string(&self.pids).unwrap_or_default();
        let wrappers: Vec<i32> = written
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .filter(|pid| running.contains(pid))
            .collect();
        // The wrappers first, then the stubs they started.
        let stubs = running.iter().filter(|pid| !wrappers.contains(pid));
        for pid in wrappers.iter().chain(stubs) {
            // SAFETY: a pid whose command line carries this test's own temporary path.
            unsafe {
                libc::kill(*pid, libc::SIGKILL);
            }
        }
    }
}

/// `/mcp reconnect`, the `/mcp` picker, `/mcp logout` and `/mcp <server>:<prompt>` on a running
/// server, and the server is gone once the screen has left. The server is the stub under a shell
/// that outlives a closed stdin and a hangup, as a server can, so only Meka stopping it ends it.
#[test]
fn the_mcp_commands_serve_the_stub_and_its_process_ends_with_the_screen() {
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../meka-mcp/tests/fixtures/mcp_stub_server.py"
    );
    let server = tempfile::tempdir().expect("a directory for the server's state");
    let state = server.path().join("state.json");
    let pids = server.path().join("pids");
    std::fs::write(
        &state,
        serde_json::json!({"tools": ["search"], "prompts": ["p"]}).to_string(),
    )
    .expect("write the server's state");
    let _stop = StopsTheServer {
        pids: pids.clone(),
        marker: state.to_string_lossy().into_owned(),
    };
    let wrapper = "echo $$ >> \"$3\"; trap '' HUP TERM; python3 \"$1\" \"$2\"; i=0; \
                   while [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done";
    let install = screen_install(
        "read",
        "",
        &format!(
            "\n[mcp]\ndeferral = \"eager\"\ngrace = \"60s\"\n\n[[mcp.servers]]\nname = \
             \"stub\"\ntransport = \"stdio\"\ncommand = \"sh\"\nargs = [\"-c\", {wrapper:?}, \
             \"stub\", {fixture:?}, {:?}, {:?}]\n",
            state.to_string_lossy(),
            pids.to_string_lossy()
        ),
    );
    install.write_script(
        r#"[
 [{"type":"text","text":"PROMPT_ANSWERED"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#,
    );
    let listed = format!("{AWAITED}Connected to 'stub'{AWAITED}/mcp");
    let prompt = format!("{AWAITED}Cleared credentials for 'stub'{AWAITED}/mcp stub:p");
    let answered = format!("{AWAITED}PROMPT_ANSWERED{AWAITED}/exit");
    let run = drive_run(
        &install,
        &[
            "/mcp reconnect stub",
            &listed,
            "\x1b",
            "/mcp logout stub",
            &prompt,
            &answered,
        ],
        false,
    );
    let [_, reconnected, picker, ..] = run.screens.as_slice() else {
        panic!("the reconnect was never said: {:#?}", run.screens);
    };
    assert!(
        reconnected.iter().any(|row| row == "• Connected to 'stub'"),
        "the reconnect is said: {reconnected:#?}"
    );
    assert!(
        picker
            .iter()
            .any(|row| row.starts_with("  stub  connected")),
        "the picker lists the server as connected: {picker:#?}"
    );
    let rows = final_screen(&run.screens);
    assert!(
        rows.iter()
            .any(|row| row == "• Cleared credentials for 'stub'"),
        "the logout is said: {rows:#?}"
    );
    let running = rows
        .iter()
        .position(|row| row == "• Running prompt 'stub:p'")
        .unwrap_or_else(|| panic!("the prompt is said as it runs: {rows:#?}"));
    assert!(
        rows[running..].iter().any(|row| row == "  PROMPT_ANSWERED"),
        "the prompt ran as a turn: {rows:#?}"
    );
    let sent: i64 = rusqlite::Connection::open(install.database())
        .expect("open the store")
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE content LIKE '%prompt p%'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert!(sent > 0, "the turn carried the rendered prompt: {rows:#?}");
    assert_eq!(run.exit, Some(0), "{rows:#?}");
    let marker = state.to_string_lossy().into_owned();
    support::wait_until(
        "the server to end with the screen",
        Duration::from_secs(15),
        || processes_running(&marker).is_empty(),
    );
}

/// `/skill <name>` typed with an image pasted sends both: the turn's message carries the skill's
/// body and the image, and the image is drawn with the invocation.
#[test]
fn a_skill_typed_with_an_image_sends_both() {
    let install = screen_install("read", "", "");
    let skill = install.config_dir().join("skills").join("looker");
    std::fs::create_dir_all(&skill).expect("skill dir");
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: looker\ndescription: Looks\n---\nSKILL_BODY_WORDS\n",
    )
    .expect("seed the skill");
    let paste = pasted_png(&install);
    let screens = run_screen(&install, TWO_TURNS, &[
        &paste,
        "/skill looker at this",
        "/exit",
    ]);
    let rows = final_screen(&screens);
    let running = rows
        .iter()
        .position(|row| row == "• Running skill 'looker'")
        .unwrap_or_else(|| panic!("the skill is said as it runs: {rows:#?}"));
    assert!(
        rows[running..].iter().any(|row| row == "  ▀▀")
            && rows[running..].iter().any(|row| row == "  First answer."),
        "the image is drawn with the invocation and the turn ran: {rows:#?}"
    );
    let content: String = rusqlite::Connection::open(install.database())
        .expect("open the store")
        .query_row(
            "SELECT content FROM messages WHERE content LIKE '%SKILL_BODY_WORDS%'",
            [],
            |row| row.get(0),
        )
        .expect("the skill's message");
    assert!(
        content.contains("SKILL_BODY_WORDS") && content.contains("\"type\":\"image\""),
        "the message carries the skill's body and the image: {content}"
    );
}

/// `--prompt` without `--oneshot` opens the screen on a turn for it: the prompt is drawn as typed
/// and answered under it.
#[test]
fn a_prompt_given_without_oneshot_runs_on_the_screen() {
    let install = screen_install("read", "", "");
    install.write_script(TWO_TURNS);
    let run = drive_run_with(
        &install,
        &["-p", "OPENING_WORDS"],
        &[&format!("{AWAITED}First answer.{AWAITED}/exit")],
        false,
    );
    let rows = final_screen(&run.screens);
    let prompt = rows
        .iter()
        .position(|row| row == "▎ OPENING_WORDS")
        .unwrap_or_else(|| panic!("the prompt is drawn: {rows:#?}"));
    let answer = rows
        .iter()
        .position(|row| row == "  First answer.")
        .unwrap_or_else(|| panic!("the prompt is answered: {rows:#?}"));
    assert!(prompt < answer, "{rows:#?}");
    assert_eq!(run.exit, Some(0), "{rows:#?}");
}

/// `/exit` with a background task running leaves the session's id and that the task is being
/// stopped on the terminal, exits 0, and records the task as interrupted.
#[test]
fn leaving_with_a_task_running_says_so_and_stops_it() {
    let install = screen_install("unrestricted", "", "\n[background]\nenabled = true\n");
    install.write_script(serde_json::json!([
        [
            {"type": "tool_use_start", "id": "t1", "name": "shell_execute"},
            {"type": "tool_use_end", "input": {
                "command": waits_a_minute_for("never"),
                "background": true,
                "timeout_ms": 600_000,
            }},
            {"type": "message_end", "stop_reason": "tool_use"},
        ],
        [
            {"type": "text", "text": "Started it."},
            {"type": "message_end", "stop_reason": "end_turn"},
        ],
    ]));
    let run = drive_run(
        &install,
        &["start it", &format!("{AWAITED}Started it.{AWAITED}/exit")],
        false,
    );
    let session = session_column(&install, "id");
    let leaving = run
        .left
        .iter()
        .position(|row| row.starts_with("Leaving session: ") && row.contains(&session))
        .unwrap_or_else(|| panic!("the session left is named: {:#?}", run.left));
    let stopping = run
        .left
        .iter()
        .position(|row| row == "(Stopping 1 background task)")
        .unwrap_or_else(|| panic!("the task's stop is said: {:#?}", run.left));
    assert!(leaving < stopping, "{:#?}", run.left);
    assert_eq!(run.exit, Some(0), "{:#?}", run.left);
    let status: String = rusqlite::Connection::open(install.database())
        .expect("open the store")
        .query_row("SELECT status FROM background_tasks", [], |row| row.get(0))
        .expect("the task's row");
    assert_eq!(status, "interrupted");
}

/// A termination while nothing runs leaves with the interrupt's status.
#[test]
fn a_termination_while_idle_leaves_with_status_130() {
    let install = screen_install("read", "", "");
    install.write_script(TWO_TURNS);
    let (pid, master) = spawn_screen(&install, false);
    let idle = format!("{AWAITED}First answer.{AWAITED}{KEYS_ONLY}");
    let screens = pump(master, &["hi", &idle], false, COLUMNS).screens;
    // SAFETY: `pid` is the child forked above, reaped below and nowhere else.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let exit = reap(pid, Some((master, "")));
    assert_eq!(exit, Some(130), "{screens:#?}");
}

/// A warning raised while the screen's session is opened, here a recorded directory that is gone,
/// is a row on the screen from its first frame.
#[test]
fn a_warning_raised_as_the_screen_opens_is_a_row() {
    let install = screen_install("read", "", "");
    let gone = install.work_dir().join("gone");
    std::fs::create_dir_all(&gone).expect("a directory to record");
    seed_session(&install, &gone, "the session");
    std::fs::remove_dir_all(&gone).expect("the directory goes");
    let screens = drive(&install, &["/exit"]);
    // The warning wraps, so it is read across the rows it was drawn on.
    let drawn = screens[0]
        .iter()
        .flat_map(|row| row.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        drawn.contains("which no longer exists; opening in"),
        "{:#?}",
        screens[0]
    );
}

/// A warning the configuration raises is said before the screen opens, on the terminal it gives
/// back: the line is there once the screen has left, and no row of the screen says it.
#[test]
fn a_warning_the_configuration_raises_is_on_the_terminal_and_not_the_screen() {
    const WARNING: &str = "[skills] additional_directories contains an empty entry; ignoring it";
    let install = screen_install("read", "", "\n[skills]\nadditional_directories = [\"\"]\n");
    install.write_script(TWO_TURNS);
    let run = drive_run(&install, &["/exit"], false);
    assert!(
        !run.screens[0].iter().any(|row| row.contains(WARNING)),
        "no row says it: {:#?}",
        run.screens[0]
    );
    assert!(
        // The line wraps at the screen's edge, so its rows are read as one.
        run.left.concat().contains(WARNING),
        "the terminal does once the screen has left: {:#?}",
        run.left
    );
}

/// A followup typed during a turn that Esc then stops is sent as the turn ends: drawn as the
/// prompt it is under the stop, and answered.
#[test]
fn a_followup_typed_before_esc_is_sent_once_the_turn_stops() {
    let install = screen_install("read", "send_class = \"followup\"", "");
    install.write_script(
        r#"[
 [{"type":"text","text":"Starting."},
  {"type":"sleep","ms":20000},
  {"type":"text","text":" Never shown."},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"text","text":"FOLLOWUP_ANSWERED"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#,
    );
    let screens = drive(&install, &[
        "go",
        &format!("{AWAITED}Starting.{AWAITED}FOLLOWUP_WORDS"),
        &format!("{AWAITED}(followup, waiting){AWAITED}\x1b"),
        &format!("{AWAITED}FOLLOWUP_ANSWERED{AWAITED}/exit"),
    ]);
    let rows = final_screen(&screens);
    let position = |what: &str| {
        rows.iter()
            .position(|row| row == what)
            .unwrap_or_else(|| panic!("no row is {what:?}: {rows:#?}"))
    };
    assert!(
        position("! Interrupted") < position("▎ FOLLOWUP_WORDS")
            && position("▎ FOLLOWUP_WORDS") < position("  FOLLOWUP_ANSWERED"),
        "the followup is sent under the stop and answered: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains("waiting")),
        "nothing is left waiting: {rows:#?}"
    );
}

/// A command that prints fast and long during a turn runs to its end: the call's row shows how
/// its output ended, as the screen streamed it, and the answer follows it.
#[test]
fn a_command_that_prints_fast_and_long_ends_before_the_answer() {
    let install = screen_install("unrestricted", "fold_steps = false", "");
    install.write_script(
        r#"[
 [{"type":"tool_use_start","id":"t1","name":"shell_execute"},
  {"type":"tool_use_end","input":{"command":"seq 1 300000"}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"AFTER_THE_OUTPUT"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#,
    );
    let screens = drive(&install, &[
        "print it",
        &format!("{AWAITED}AFTER_THE_OUTPUT{AWAITED}/exit"),
    ]);
    let rows = final_screen(&screens);
    let call = rows
        .iter()
        .position(|row| row == "• shell_execute seq 1 300000")
        .unwrap_or_else(|| panic!("the call: {rows:#?}"));
    // The output's lines drawn under the call, up to the count of those out of view: from its
    // end, as it streamed, where a replay of the result draws its opening.
    let drawn: Vec<u64> = rows[call + 1..]
        .iter()
        .take_while(|row| row.starts_with("  └ ") || row.starts_with("    "))
        .filter_map(|row| row.trim_start_matches("  └ ").trim().parse().ok())
        .collect();
    assert!(
        drawn.iter().max().is_some_and(|line| *line > 250_000),
        "the call's row shows how the output ended: {rows:#?}"
    );
    let answer = rows
        .iter()
        .position(|row| row == "  AFTER_THE_OUTPUT")
        .unwrap_or_else(|| panic!("the answer: {rows:#?}"));
    assert!(call < answer, "{rows:#?}");
    assert!(
        rows[answer..]
            .iter()
            .any(|row| row.starts_with("• Finished at ")),
        "the turn finished: {rows:#?}"
    );
}

/// A failed inbox turn says what failed, then the turn's closing row, then when the message will
/// be tried again.
#[test]
fn a_failed_inbox_turn_says_its_error_its_end_then_the_retry() {
    let install = screen_install("read", "", "\n[schedule]\npoll_interval = \"200ms\"\n");
    let session = seed_session(&install, &install.work_dir(), "seed");
    support::plant_inbox_item(&install.database(), &session, "followup", "ITEM_WORDS");
    install.write_script(
        r#"[
 [{"type":"fail_exhausted","message":"insufficient_quota","resets_after_secs":3600}]
]"#,
    );
    let screens = drive(&install, &[&format!(
        "{AWAITED}Trying the message again at{AWAITED}/exit"
    )]);
    let rows = final_screen(&screens);
    let position = |what: &str, found: &dyn Fn(&String) -> bool| {
        rows.iter()
            .position(found)
            .unwrap_or_else(|| panic!("no row shows {what}: {rows:#?}"))
    };
    // The failure in the words its record keeps, the provider's own under them.
    let error = position("the error", &|row: &String| row.starts_with("■ "));
    assert!(
        rows.get(error + 1)
            .is_some_and(|row| row.contains("insufficient_quota")),
        "{rows:#?}"
    );
    let ended = position("the end row", &|row: &String| {
        row.starts_with("• Failed at ")
    });
    let retried = position("the retry", &|row: &String| {
        row.starts_with("• Trying the message again at ")
    });
    assert!(error < ended && ended < retried, "{rows:#?}");
}

/// A turn under `[session].turn_retention` that compacts and then deletes the turns past it keeps
/// what the screen drew: the deleted turn's rows and what the turn said of the deletion stay.
#[test]
fn a_turn_that_sweeps_expired_turns_keeps_its_rows_as_drawn() {
    let install = screen_install(
        "read",
        "",
        "\n[session]\nturn_retention = \"1h\"\ncompact_checkpoint = false\n",
    );
    seed_session(&install, &install.work_dir(), "seed");
    let long_ago = (chrono::Utc::now() - chrono::Duration::days(2)).to_rfc3339();
    rusqlite::Connection::open(install.database())
        .expect("open the store")
        .execute("UPDATE turns SET started_at = ?1, ended_at = ?1", [
            &long_ago,
        ])
        .expect("the seeded turn ended two days ago");
    install.write_script(
        r#"[
 [{"type":"text","text":"The person said seed."},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"text","text":"NOW_ANSWERED"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#,
    );
    let screens = drive(&install, &[
        "now",
        &format!("{AWAITED}NOW_ANSWERED{AWAITED}/exit"),
    ]);
    let rows = final_screen(&screens);
    let position = |what: &str, found: &dyn Fn(&String) -> bool| {
        rows.iter()
            .position(found)
            .unwrap_or_else(|| panic!("no row shows {what}: {rows:#?}"))
    };
    let seeded = position("the deleted turn", &|row: &String| row == "  Seeded.");
    let prompt = position("the prompt", &|row: &String| row == "▎ now");
    let swept = position("the deletion", &|row: &String| {
        row.starts_with("! Deleted ") && row.contains("turn(s) older than 1 hour")
    });
    let answer = position("the answer", &|row: &String| row == "  NOW_ANSWERED");
    assert!(
        seeded < prompt && prompt < answer && prompt < swept,
        "{rows:#?}"
    );
}

/// `/compact` leaves the rows above it as they were drawn: a turn's live wording, here the
/// nudge's count, which the log's replay words otherwise, stays.
#[test]
fn compact_keeps_the_live_rows_above_it() {
    let install = screen_install("read", "", "\n[session]\ncompact_checkpoint = false\n");
    install.write_script(
        r#"[
 [{"type":"tool_use_start","id":"t1","name":"checklist_add"},
  {"type":"tool_use_end","input":{"items":["write the tests"]}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"I have planned it."},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"tool_use_start","id":"t2","name":"checklist_edit"},
  {"type":"tool_use_end","input":{"id":1,"status":"completed"}},
  {"type":"message_end","stop_reason":"tool_use"}],
 [{"type":"text","text":"Done."},
  {"type":"message_end","stop_reason":"end_turn"}],
 [{"type":"text","text":"The tests were planned and written."},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#,
    );
    let screens = drive(&install, &["plan and do it", "/compact", "/exit"]);
    let rows = final_screen(&screens);
    let nudge = rows
        .iter()
        .position(|row| row == "• Checklist: 1 open item, continuing, nudge 1 of 3")
        .unwrap_or_else(|| panic!("the nudge's live row stays: {rows:#?}"));
    let compacted = rows
        .iter()
        .position(|row| row.contains("Context compacted"))
        .unwrap_or_else(|| panic!("the compaction's row: {rows:#?}"));
    assert!(nudge < compacted, "{rows:#?}");
}

/// An inline sub-agent's activity is drawn under its spawn call while it runs. The sub-agent's
/// command waits for a file the screen's own `!touch` writes, which runs beside the turn, once the
/// activity is on screen.
#[test]
fn an_inline_sub_agent_s_activity_shows_under_its_spawn_call() {
    let install = screen_install("unrestricted", "", "");
    install.write_script(serde_json::json!([
        [
            {"type": "tool_use_start", "id": "t1", "name": "agent_spawn"},
            {"type": "tool_use_end", "input": {"prompt": "wait for the file"}},
            {"type": "message_end", "stop_reason": "tool_use"},
        ],
        [
            {"type": "tool_use_start", "id": "c1", "name": "shell_execute"},
            {"type": "tool_use_end", "input": {
                "command": format!(
                    "{}; [ -e released ] && echo FILE_$((1 + 1))_RELEASED",
                    waits_a_minute_for("released")
                ),
            }},
            {"type": "message_end", "stop_reason": "tool_use"},
        ],
        [
            {"type": "text", "text": "CHILD_DONE"},
            {"type": "message_end", "stop_reason": "end_turn"},
        ],
        [
            {"type": "text", "text": "PARENT_DONE"},
            {"type": "message_end", "stop_reason": "end_turn"},
        ],
    ]));
    let screens = drive(&install, &[
        "delegate it",
        &format!("{AWAITED}shell_execute{AWAITED}!touch released"),
        &format!("{AWAITED}PARENT_DONE{AWAITED}/exit"),
    ]);
    let running = screens
        .get(1)
        .unwrap_or_else(|| panic!("the sub-agent's call was never drawn: {screens:#?}"));
    let spawn = running
        .iter()
        .position(|row| row == "• agent_spawn wait for the file")
        .unwrap_or_else(|| panic!("the spawn call: {running:#?}"));
    assert!(
        running
            .get(spawn + 1)
            .is_some_and(|row| row.starts_with("  └ shell_execute: i=0; while")),
        "the sub-agent's call is under it: {running:#?}"
    );
    let released: i64 = rusqlite::Connection::open(install.database())
        .expect("open the store")
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE content LIKE '%FILE_2_RELEASED%'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert!(
        released > 0,
        "the screen's command ran during the turn and released the sub-agent: {screens:#?}"
    );
}

/// `/subagent` lists the session's sub-agents, and the pick opens the view of one in place of the
/// transcript and the composer: its conversation, with a last row that names it, says whether it
/// runs and names the keys. Esc goes back to the list and `q` closes; a sub-agent that has
/// finished is read the same way, and the transcript's keys act on the conversation on view,
/// whose paths are shown against the directory the sub-agent works in. The sub-agent's command
/// waits for a file the screen's own `!touch` writes, once the view of it at work has been seen
/// and left.
#[test]
fn the_sub_agent_view_shows_one_at_work_and_one_that_finished() {
    // Each call on a row of its own, where its path is read.
    let install = screen_install("unrestricted", "fold_steps = false", "");
    let directory = install.work_dir().join("sub");
    std::fs::create_dir(&directory).expect("the sub-agent's directory");
    std::fs::write(directory.join("note.txt"), "NOTED").expect("a file to read");
    // As the sub-agent is told its directory: the OS's own spelling of it, which on macOS resolves
    // the temporary directory's symlink into `/private`.
    let directory = std::fs::canonicalize(&directory).expect("its canonical spelling");
    install.write_script(serde_json::json!([
        [
            {"type": "tool_use_start", "id": "t1", "name": "agent_spawn"},
            {"type": "tool_use_end", "input": {
                "prompt": "wait for the file",
                "working_directory": "sub",
            }},
            {"type": "message_end", "stop_reason": "tool_use"},
        ],
        [
            {"type": "tool_use_start", "id": "c1", "name": "shell_execute"},
            {"type": "tool_use_end", "input": {"command": waits_a_minute_for("released")}},
            {"type": "message_end", "stop_reason": "tool_use"},
        ],
        [
            {"type": "tool_use_start", "id": "c2", "name": "file_read"},
            {"type": "tool_use_end", "input": {"path": directory.join("note.txt")}},
            {"type": "message_end", "stop_reason": "tool_use"},
        ],
        [
            {"type": "text", "text": "CHILD_DONE"},
            {"type": "message_end", "stop_reason": "end_turn"},
        ],
        [
            {"type": "text", "text": "PARENT_DONE"},
            {"type": "message_end", "stop_reason": "end_turn"},
        ],
    ]));
    let keys = "PgUp/PgDn to scroll · Esc to go back · q to close";
    let screens = drive(&install, &[
        "delegate it",
        &format!("{AWAITED}shell_execute{AWAITED}/subagent"),
        &format!("{AWAITED}running  wait for the file{AWAITED}\r"),
        &format!("{AWAITED}· running · wait for the file{AWAITED}\x1b"),
        &format!("{AWAITED}running  wait for the file{AWAITED}q{KEYS_ONLY}"),
        &format!("{INTO_THE_TURN}!touch sub/released"),
        &format!("{AWAITED}PARENT_DONE{AWAITED}/subagent"),
        &format!("{AWAITED}finished  wait for the file{AWAITED}\r"),
        // Ctrl+O, which opens every call of the conversation on screen: the sub-agent's.
        &format!("{AWAITED}· finished · wait for the file{AWAITED}\x0f"),
        &format!("{AWAITED}  $ i=0; while{AWAITED}q{KEYS_ONLY}"),
        "/subagent",
        &format!("{AWAITED}finished  wait for the file{AWAITED}\r"),
        // Ctrl+C, which closes the view while nothing runs.
        &format!("{AWAITED}· finished · wait for the file{AWAITED}\x03"),
        "/exit",
    ]);
    // The last row of a view: the sub-agent's id as the list shortened it, then the rest.
    let names_it = |row: &str, state: &str| {
        let rest = format!(" · {state} · wait for the file  {keys}");
        row.strip_prefix("  ")
            .and_then(|row| row.strip_suffix(rest.as_str()))
            .is_some_and(|id| id.len() == 8 && id.chars().all(|digit| digit.is_ascii_hexdigit()))
    };
    let at_work = screens
        .get(3)
        .unwrap_or_else(|| panic!("the view never opened: {screens:#?}"));
    assert!(
        at_work.last().is_some_and(|row| names_it(row, "running")),
        "the last row names the sub-agent at work: {at_work:#?}"
    );
    assert!(
        at_work.iter().any(|row| row == "▎ wait for the file")
            && at_work
                .iter()
                .any(|row| row.starts_with("• shell_execute i=0; while")),
        "its task and the call it runs: {at_work:#?}"
    );
    assert!(
        !at_work.iter().any(|row| row.contains("delegate it")),
        "in place of the session's transcript and the composer: {at_work:#?}"
    );
    let list = screens
        .get(4)
        .unwrap_or_else(|| panic!("Esc never went back to the list: {screens:#?}"));
    assert!(
        list.iter().any(|row| row.contains("delegate it"))
            && list.last().map(String::as_str) == Some("  Enter to select · Esc to close"),
        "the list, over the session's transcript again: {list:#?}"
    );
    let finished = screens
        .get(8)
        .unwrap_or_else(|| panic!("the finished sub-agent's view never opened: {screens:#?}"));
    assert!(
        finished.last().is_some_and(|row| names_it(row, "finished")),
        "the last row says it has finished: {finished:#?}"
    );
    assert!(
        finished.iter().any(|row| row == "  CHILD_DONE")
            && !finished.iter().any(|row| row.contains("PARENT_DONE")),
        "what it said, and nothing of the session's: {finished:#?}"
    );
    assert!(
        finished.iter().any(|row| row == "• file_read note.txt"),
        "a path under the sub-agent's directory is shown from there: {finished:#?}"
    );
    let opened = screens
        .get(9)
        .unwrap_or_else(|| panic!("Ctrl+O never opened the sub-agent's call: {screens:#?}"));
    assert!(
        opened.last().is_some_and(|row| names_it(row, "finished")),
        "the view stays, its call opened: {opened:#?}"
    );

    let closed = screens
        .get(10)
        .unwrap_or_else(|| panic!("`q` never closed the view: {screens:#?}"));
    assert!(
        closed.iter().any(|row| row == "  PARENT_DONE")
            && closed.last().is_some_and(|row| is_bottom_row(row)),
        "`q` gives the session's screen back: {closed:#?}"
    );
    assert!(
        !closed.iter().any(|row| row.starts_with("  $ ")),
        "whose own calls the key left as they were: {closed:#?}"
    );
    let closed = final_screen(&screens);
    assert!(
        screens.len() == 14
            && closed.iter().any(|row| row == "  PARENT_DONE")
            && closed.last().is_some_and(|row| is_bottom_row(row)),
        "and so does Ctrl+C: {closed:#?}"
    );
}

/// The status row counts the session's background tasks apart from its sub-agents: a background
/// command and a background spawn read as one of each, the spawn's own run not counted as a task.
/// Both sessions then wait in a command of their own, whichever of the two takes which round.
#[test]
fn the_status_row_counts_a_background_spawn_as_a_sub_agent_and_not_a_task() {
    let install = screen_install("unrestricted", "", "\n[background]\nenabled = true\n");
    let waits = serde_json::json!([
        {"type": "tool_use_start", "id": "w1", "name": "shell_execute"},
        {"type": "tool_use_end", "input": {"command": waits_a_minute_for("released")}},
        {"type": "message_end", "stop_reason": "tool_use"},
    ]);
    install.write_script(serde_json::json!([
        [
            {"type": "tool_use_start", "id": "t1", "name": "shell_execute"},
            {"type": "tool_use_end", "input": {
                "command": waits_a_minute_for("released"),
                "background": true,
                "timeout_ms": 600_000,
            }},
            {"type": "message_end", "stop_reason": "tool_use"},
        ],
        [
            {"type": "text", "text": "TASK_STARTED"},
            {"type": "message_end", "stop_reason": "end_turn"},
        ],
        [
            {"type": "tool_use_start", "id": "s1", "name": "agent_spawn"},
            {"type": "tool_use_end", "input": {"prompt": "wait for the file", "background": true}},
            {"type": "message_end", "stop_reason": "tool_use"},
        ],
        waits,
        waits,
    ]));
    let counted = format!("{AWAITED}1 background task · 1 sub-agent{AWAITED}{KEYS_ONLY}");
    let screens = drive(&install, &[
        "start the task",
        "spawn it",
        &counted,
        &format!("{INTO_THE_TURN}/exit"),
    ]);
    let rows = screens
        .get(2)
        .unwrap_or_else(|| panic!("the screen never counted both: {screens:#?}"));
    assert!(
        rows.iter()
            .any(|row| row.ends_with("1 background task · 1 sub-agent")),
        "one of each, the spawn's run not a task: {rows:#?}"
    );
}

/// `/cd` while a turn runs is refused, in a panel naming the command, as every command that waits
/// for the session to be idle is: the session's directory stays where the turn is working.
#[test]
fn a_cd_typed_during_a_turn_is_refused() {
    let install = screen_install("read", "", "");
    let cd = format!("{INTO_THE_TURN}/cd /");
    let screens = run_screen(&install, SLOW_ANSWER, &["hi", &cd, "\x1b", "/exit"]);
    let refused = &screens[2];
    assert!(
        refused
            .iter()
            .any(|row| row == "  `/cd` cannot run while a turn is running"),
        "the refusal names the command: {refused:#?}"
    );
    let rows = final_screen(&screens);
    assert!(
        rows.iter().any(|row| row == "  done at last"),
        "the turn ended on its own: {rows:#?}"
    );
    let directory: String = rusqlite::Connection::open(install.database())
        .expect("open the store")
        .query_row("SELECT working_directory FROM sessions", [], |row| {
            row.get(0)
        })
        .expect("the session's row");
    assert!(
        !rows
            .iter()
            .any(|row| row.contains("Working directory set to")),
        "nothing was moved: {rows:#?}"
    );
    assert_ne!(directory, "/", "the session's directory stays: {rows:#?}");
}

/// A followup typed during a turn the person then leaves is an inbox item: it is still waiting
/// when the session is resumed, drawn as the followup it is, and no turn has read it.
#[test]
fn a_followup_left_at_exit_waits_on_resume() {
    let install = screen_install(
        "read",
        "send_class = \"followup\"",
        "\n[schedule]\npoll_interval = \"30m\"\n",
    );
    install.write_script(LONG_TURN);
    let left = drive(&install, &[
        "go",
        &format!("{AWAITED}Starting.{AWAITED}LEFT_AT_EXIT"),
        &format!("{AWAITED}(followup, waiting){AWAITED}{INTO_THE_TURN}/exit"),
    ]);
    let stamps: (Option<String>, Option<String>) = rusqlite::Connection::open(install.database())
        .expect("open the store")
        .query_row(
            "SELECT appended_at, withdrawn_at FROM inbox_items WHERE body = 'LEFT_AT_EXIT'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap_or_else(|error| panic!("the followup is an inbox item ({error}): {left:#?}"));
    assert_eq!(stamps, (None, None), "the followup waits: {left:#?}");
    let resumed = drive(&install, &[
        &format!("{AWAITED}LEFT_AT_EXIT{AWAITED}{KEYS_ONLY}"),
        "/exit",
    ]);
    let rows = &resumed[1];
    let at = rows
        .iter()
        .position(|row| row.contains("LEFT_AT_EXIT"))
        .unwrap_or_else(|| panic!("the followup is drawn on resume: {rows:#?}"));
    assert!(
        rows.get(at..)
            .unwrap_or_default()
            .iter()
            .take(3)
            .any(|row| row.contains("(followup, waiting)")),
        "drawn as the followup that waits: {rows:#?}"
    );
}

/// Several followups typed during one turn wait together, and one turn reads them all once the
/// turn they were typed during has ended.
#[test]
fn several_followups_typed_during_a_turn_are_read_by_one_turn() {
    let install = screen_install("unrestricted", "send_class = \"followup\"", "");
    install.write_script(serde_json::json!([
        [
            {"type": "tool_use_start", "id": "w1", "name": "shell_execute"},
            {"type": "tool_use_end", "input": {"command": waits_a_minute_for("released")}},
            {"type": "message_end", "stop_reason": "tool_use"},
        ],
        [
            {"type": "text", "text": "FIRST_TURN_DONE"},
            {"type": "message_end", "stop_reason": "end_turn"},
        ],
        [
            {"type": "text", "text": "BOTH_READ"},
            {"type": "message_end", "stop_reason": "end_turn"},
        ],
    ]));
    let screens = drive(&install, &[
        "go",
        &format!("{AWAITED}shell_execute{AWAITED}ONE_FOLLOWUP"),
        &format!("{AWAITED}ONE_FOLLOWUP{AWAITED}TWO_FOLLOWUP"),
        &format!("{AWAITED}TWO_FOLLOWUP{AWAITED}!touch released"),
        &format!("{AWAITED}BOTH_READ{AWAITED}/exit"),
    ]);
    let connection = rusqlite::Connection::open(install.database()).expect("open the store");
    let turns: i64 = connection
        .query_row("SELECT COUNT(*) FROM turns", [], |row| row.get(0))
        .expect("count the turns");
    assert_eq!(turns, 2, "the typed turn and one for both: {screens:#?}");
    let together: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE content LIKE '%ONE_FOLLOWUP%' AND content LIKE \
             '%TWO_FOLLOWUP%'",
            [],
            |row| row.get(0),
        )
        .expect("count the messages");
    assert_eq!(together, 1, "one message carries both: {screens:#?}");
}

/// A warning raised while the runtime opens, before any session is held, here a readable directory
/// that does not resolve, is a row on the screen from its first frame: the screen's log queue
/// takes it, and the terminal does not.
#[test]
fn a_warning_raised_as_the_runtime_opens_is_a_row() {
    const WARNING: &str = "does not resolve; ignoring it";
    let install = screen_install(
        "read",
        "",
        "\n[shell]\nadditional_readable_directories = [\"/nonexistent/meka-test\"]\n",
    );
    install.write_script(TWO_TURNS);
    let run = drive_run(&install, &["/exit"], false);
    let drawn = run.screens[0]
        .iter()
        .flat_map(|row| row.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(drawn.contains(WARNING), "{:#?}", run.screens[0]);
    assert!(
        !run.left.concat().contains(WARNING),
        "the terminal is not written to: {:#?}",
        run.left
    );
}

/// A prompt whose turn is stopped before anything was answered stays in the conversation: what a
/// person typed is theirs, kept whatever the turn made of it.
#[test]
fn a_prompt_stopped_before_any_answer_is_kept() {
    let install = screen_install("read", "", "");
    install.write_script(
        r#"[
 [{"type":"sleep","ms":60000},
  {"type":"text","text":"NEVER_ANSWERED"},
  {"type":"message_end","stop_reason":"end_turn"}]
]"#,
    );
    let screens = drive(&install, &[
        "KEEP_THIS_PROMPT",
        &format!("{INTO_THE_TURN}\x1b"),
        &format!("{AWAITED}Interrupted{AWAITED}/exit"),
    ]);
    let (prompts, withdrawals): (i64, i64) = rusqlite::Connection::open(install.database())
        .expect("open the store")
        .query_row(
            "SELECT COUNT(*) FILTER (WHERE content LIKE '%KEEP_THIS_PROMPT%'), \
                    COUNT(*) FILTER (WHERE kind = 'repair') FROM messages",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("count the messages");
    assert_eq!(
        (prompts, withdrawals),
        (1, 0),
        "the prompt is stored and not taken back: {screens:#?}"
    );
}

/// Whether the store holds a credential for account `name`, as `meka account list` says it.
fn is_authenticated(install: &Install, name: &str) -> bool {
    let listed = install
        .meka(&["account", "list", "--format", "json"])
        .output()
        .expect("list the accounts");
    let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).expect("a listing");
    listed["accounts"]
        .as_array()
        .expect("accounts")
        .iter()
        .any(|account| account["name"] == name && account["authenticated"] == "yes")
}

/// A flag that says a secret is on stdin meets a person where stdin is a terminal: they are
/// asked for it by name, the line they type is the secret with no end of input after it, and
/// none of it is echoed.
#[test]
fn a_secret_read_from_a_terminal_is_one_line_asked_for_and_not_echoed() {
    let install = Install::new();
    install.write_config(
        "[accounts.work]\nbackend = \"anthropic-messages\"\n\n[[mcp.servers]]\nname = \"api\"\n\
         transport = \"http\"\nurl = \"http://127.0.0.1:9/mcp\"\n",
    );
    for (args, asked) in [
        (
            &["account", "login", "work", "--api-key-stdin"][..],
            "Enter your API key:",
        ),
        (
            &["mcp", "login", "api", "--auth-token-stdin"],
            "Enter your bearer token:",
        ),
    ] {
        let run = drive_command(&install, args, &[&format!(
            "{AWAITED}{asked}{AWAITED}TYPED_SECRET"
        )]);
        assert_eq!(
            run.exit,
            Some(0),
            "{args:?}: the line ends the read: {:#?}",
            run.left
        );
        assert!(
            !String::from_utf8_lossy(&run.output).contains("TYPED_SECRET"),
            "{args:?}: {:#?}",
            run.left
        );
    }
    assert!(is_authenticated(&install, "work"));
    assert_eq!(support::mcp_credentials(&install, "api"), ["bearer token"]);
}

/// A `claude-subscription` account signs in two ways, so a person at the terminal is asked
/// which: the long-lived token is then asked for and stored with no browser login begun, and the
/// browser login is begun as it is when nobody is asked.
#[test]
fn a_person_is_asked_how_a_claude_account_signs_in() {
    let install = Install::new();
    install.write_config("[accounts.sub]\nbackend = \"claude-subscription\"\n");
    const MENU: &str = "2. Long-lived token";

    let run = drive_command(&install, &["account", "login", "sub"], &[
        &format!("{AWAITED}{MENU}{AWAITED}2"),
        &format!("{AWAITED}Enter your long-lived token:{AWAITED}TYPED_SECRET"),
    ]);
    assert_eq!(run.exit, Some(0), "{:#?}", run.left);
    let said = run.left.concat();
    assert!(said.contains("Sign in with:"), "{:#?}", run.left);
    assert!(!said.contains("open this URL"), "{:#?}", run.left);
    assert!(
        !String::from_utf8_lossy(&run.output).contains("TYPED_SECRET"),
        "{:#?}",
        run.left
    );
    assert!(is_authenticated(&install, "sub"));

    let run = drive_command(&install, &["account", "login", "sub"], &[&format!(
        "{AWAITED}{MENU}{AWAITED}1"
    )]);
    assert!(
        run.left.concat().contains("open this URL in your browser"),
        "{:#?}",
        run.left
    );
}

/// A person at the terminal is asked how an MCP server is logged in to, whatever it holds. The
/// bearer token chosen is asked for and stored, and the question and the token are asked again
/// of a server that has one. OAuth, chosen over the bearer, runs the flow and asks for no
/// token, and a flow that does not complete leaves the bearer and writes no `[auth]` block. A
/// disabled server, which no flow connects, is asked for a bearer token and nothing else.
#[test]
fn a_person_is_asked_how_an_mcp_server_is_logged_in_to() {
    let install = Install::new();
    install.write_config(
        "[[mcp.servers]]\nname = \"api\"\ntransport = \"http\"\nurl = \
         \"http://127.0.0.1:9/mcp\"\n\n[[mcp.servers]]\nname = \"off\"\ntransport = \"http\"\n\
         url = \"http://127.0.0.1:9/mcp\"\ndisabled = true\n",
    );
    let written =
        || std::fs::read_to_string(install.config_dir().join("config.toml")).expect("the config");
    const MENU: &str = "2. Bearer token";
    const ASKED: &str = "Enter your bearer token:";

    for secret in ["TYPED_SECRET", "ANOTHER_SECRET"] {
        let run = drive_command(&install, &["mcp", "login", "api"], &[
            &format!("{AWAITED}{MENU}{AWAITED}2"),
            &format!("{AWAITED}{ASKED}{AWAITED}{secret}"),
        ]);
        assert_eq!(run.exit, Some(0), "{secret}: {:#?}", run.left);
        assert!(
            run.left.concat().contains("Log in with:"),
            "{secret}: {:#?}",
            run.left
        );
        assert!(
            !String::from_utf8_lossy(&run.output).contains(secret),
            "{:#?}",
            run.left
        );
        assert_eq!(support::mcp_credentials(&install, "api"), ["bearer token"]);
    }

    // Nothing answers at the server's address, which the flow is the one to find out.
    let run = drive_command(&install, &["mcp", "login", "api"], &[&format!(
        "{AWAITED}{MENU}{AWAITED}1"
    )]);
    let said = String::from_utf8_lossy(&run.output);
    assert_eq!(run.exit, Some(1), "{:#?}", run.left);
    assert!(said.contains("OAuth authorization"), "{:#?}", run.left);
    assert!(!said.contains(ASKED), "{:#?}", run.left);
    assert_eq!(support::mcp_credentials(&install, "api"), ["bearer token"]);
    assert!(!written().contains("auth"), "{}", written());

    let run = drive_command(&install, &["mcp", "login", "off"], &[&format!(
        "{AWAITED}{ASKED}{AWAITED}TYPED_SECRET"
    )]);
    assert_eq!(run.exit, Some(0), "{:#?}", run.left);
    assert!(
        !run.left.concat().contains("Log in with:"),
        "{:#?}",
        run.left
    );
    assert_eq!(support::mcp_credentials(&install, "off"), ["bearer token"]);
}

/// A bearer token chosen at the terminal for a server logged in to with OAuth is asked for and
/// replaces the login: the token is stored and the entry's `[auth]` block dropped.
#[test]
fn a_bearer_token_chosen_at_the_terminal_replaces_an_mcp_server_s_oauth_login() {
    let install = Install::new();
    install.write_config(
        "[[mcp.servers]]\nname = \"api\"\ntransport = \"http\"\nurl = \
         \"http://127.0.0.1:9/mcp\"\n\n[mcp.servers.auth]\ntype = \"oauth\"\n",
    );

    let run = drive_command(&install, &["mcp", "login", "api"], &[
        &format!("{AWAITED}2. Bearer token{AWAITED}2"),
        &format!("{AWAITED}Enter your bearer token:{AWAITED}TYPED_SECRET"),
    ]);

    assert_eq!(run.exit, Some(0), "{:#?}", run.left);
    assert!(
        !String::from_utf8_lossy(&run.output).contains("TYPED_SECRET"),
        "{:#?}",
        run.left
    );
    assert_eq!(support::mcp_credentials(&install, "api"), ["bearer token"]);
    let written =
        std::fs::read_to_string(install.config_dir().join("config.toml")).expect("the config");
    assert!(
        written.contains("http://127.0.0.1:9/mcp") && !written.contains("auth"),
        "{written}"
    );
}

/// `meka mcp add` asks a person how to log in to a server that wants authorization and whose
/// challenge names no OAuth metadata, ahead of writing anything: the bearer token they choose is
/// stored with the entry, and an interrupt at the question leaves no entry. A challenge that
/// names the metadata is the server stating OAuth: nothing is asked and the flow runs.
#[test]
fn an_add_asks_how_to_log_in_where_the_server_s_challenge_does_not_say() {
    let install = Install::new();
    let challenged = |challenge: &'static str| {
        let port = support::spawn_http_listener(move |_request| {
            format!(
                "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: {challenge}\r\nContent-Length: \
                 0\r\n\r\n"
            )
        });
        format!("http://127.0.0.1:{port}/mcp")
    };
    let written =
        || std::fs::read_to_string(install.config_dir().join("config.toml")).unwrap_or_default();
    const MENU: &str = "2. Bearer token";

    let url = challenged("Bearer realm=\"mcp\"");
    let run = drive_command(&install, &["mcp", "add", "left", &url], &[&format!(
        "{AWAITED}{MENU}{AWAITED}\u{3}"
    )]);
    assert_ne!(run.exit, Some(0), "{:#?}", run.left);
    assert!(!written().contains("left"), "{}", written());

    let run = drive_command(&install, &["mcp", "add", "api", &url], &[
        &format!("{AWAITED}{MENU}{AWAITED}2"),
        &format!("{AWAITED}Enter your bearer token:{AWAITED}TYPED_SECRET"),
    ]);
    assert_eq!(run.exit, Some(0), "{:#?}", run.left);
    assert!(
        !String::from_utf8_lossy(&run.output).contains("TYPED_SECRET"),
        "{:#?}",
        run.left
    );
    assert_eq!(support::mcp_credentials(&install, "api"), ["bearer token"]);
    assert!(
        written().contains(&url) && !written().contains("auth"),
        "{}",
        written()
    );

    // Nothing answers where the metadata is said to be, which the flow is the one to find out.
    let url = challenged("Bearer realm=\"mcp\", resource_metadata=\"http://127.0.0.1:9/meta\"");
    let run = drive_command(&install, &["mcp", "add", "stated", &url], &[]);
    let said = String::from_utf8_lossy(&run.output);
    assert!(said.contains("OAuth authorization"), "{:#?}", run.left);
    assert!(!said.contains("Log in with:"), "{:#?}", run.left);
}

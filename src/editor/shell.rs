//! Shell commands over the selections: `|` pipes each one through a command
//! and puts the output in its place; `!` and `A-!` insert a command's output
//! before or after each one.
//!
//! The keys open the `:` prompt with `pipe `, `insert-output ` or
//! `append-output ` already typed, so Up recalls the earlier ones and the ex
//! commands work typed out too. Commands run under `sh -c`, once per
//! selection; any failure leaves the buffer as it was.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::edits::Span;
use super::*;

/// How long a command may hold the editor before it is stopped.
const TIMEOUT: Duration = Duration::from_secs(10);

/// What a shell command does with the selections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellMode {
    /// Each selection is the command's input; its output replaces it.
    Pipe,
    /// The output goes in before each selection.
    Insert,
    /// The output goes in after each selection.
    Append,
}

impl ShellMode {
    pub fn ex_name(self) -> &'static str {
        match self {
            ShellMode::Pipe => "pipe",
            ShellMode::Insert => "insert-output",
            ShellMode::Append => "append-output",
        }
    }
}

/// Run `cmd` under `sh -c` with `input` on stdin; its stdout on success, else
/// the first line it complained with. Output's `\r\n` become `\n`, as the
/// buffer holds them.
pub fn run(cmd: &str, input: Option<&str>) -> Result<String, String> {
    run_within(cmd, input, TIMEOUT)
}

/// `run`, giving the command and everything it started `timeout` to finish.
///
/// The deadline covers reading the output too, not just waiting for `sh`: a
/// job it left running in the background (`cmd &`) holds the output pipe
/// open after `sh` has exited, and reading to its end would wait on that job
/// for as long as it lives, with the editor frozen.
fn run_within(cmd: &str, input: Option<&str>, timeout: Duration) -> Result<String, String> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own process group, so stopping it stops what it started too.
        .process_group(0)
        .spawn()
        .map_err(|e| format!("sh: {e}"))?;
    let group = child.id() as libc::pid_t;
    // Everything in the group. The group outlives `sh` while anything it
    // started is still running, which is exactly when this is needed.
    let stop = |child: &mut std::process::Child| {
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
        let _ = child.wait();
    };
    let stopped = |what: &str| format!("{cmd}: {what} after {:?}, stopped", timeout);
    // Writing and reading on their own threads: a command that fills its
    // output pipe before it has read all its input would otherwise wait on
    // us while we wait on it.
    if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
        let input = input.to_owned();
        std::thread::spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
        });
    }
    // Each pipe is read to its end on a thread that hands the bytes over a
    // channel, so the wait for them can give up at the deadline.
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            let _ = tx.send(buf);
        });
        rx
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
            Ok(None) => {
                stop(&mut child);
                return Err(stopped("still running"));
            }
            Err(e) => return Err(format!("{cmd}: {e}")),
        }
    };
    let left = || deadline.saturating_duration_since(Instant::now());
    let Ok(out) = stdout.recv_timeout(left()) else {
        stop(&mut child);
        return Err(stopped("a background job kept its output open"));
    };
    if !status.success() {
        let err = stderr.recv_timeout(left()).unwrap_or_default();
        let err = String::from_utf8_lossy(&err);
        let first = err
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(str::to_owned);
        return Err(first.unwrap_or_else(|| format!("{cmd}: exited with {status}")));
    }
    Ok(String::from_utf8_lossy(&out).replace("\r\n", "\n"))
}

/// A command's output trailing a line break that the text it stands in for
/// didn't have — `echo`, `date`, `sort` on part of a line — loses it.
fn fit(mut out: String, like: &str) -> String {
    if !like.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }
    out
}

impl Editor {
    /// `|`, `!`, `A-!`: open the prompt with the ex command typed.
    pub(crate) fn shell_prompt(&mut self, mode: ShellMode) {
        self.keep_selection = true;
        self.command_line = format!("{} ", mode.ex_name());
        self.set_mode(Mode::Command);
    }

    /// `:pipe`, `:insert-output`, `:append-output`. A bare caret pipes its
    /// whole line, the way `!!` filters it in vim.
    pub(crate) fn shell_command(&mut self, mode: ShellMode, cmd: &str) {
        if cmd.trim().is_empty() {
            self.set_status(format!("Usage: :{} <shell command>", mode.ex_name()));
            return;
        }
        let mut spans = self.selection_spans();
        if mode == ShellMode::Pipe {
            let doc = self.doc();
            for span in spans.iter_mut().filter(|s| s.caret) {
                let line = doc.text.char_to_line(span.from);
                *span = Span {
                    from: doc.line_start(line),
                    to: doc.text.line_to_char((line + 1).min(doc.text.len_lines())),
                    backward: false,
                    caret: false,
                };
            }
        }
        let texts: Vec<String> = {
            let text = &self.doc().text;
            spans
                .iter()
                .map(|s| text.slice(s.from..s.to).to_string())
                .collect()
        };
        // A pipe runs once per distinct input — fifty cursors on the same
        // word don't need fifty `sort`s. Inserting runs every time, so
        // `!uuidgen` at each cursor gives each its own.
        let mut seen: HashMap<&str, String> = HashMap::new();
        let mut outputs = Vec::with_capacity(spans.len());
        for text in &texts {
            let out = match mode {
                ShellMode::Pipe => match seen.get(text.as_str()) {
                    Some(out) => out.clone(),
                    None => match run(cmd, Some(text)) {
                        Ok(out) => {
                            seen.insert(text, out.clone());
                            out
                        }
                        Err(e) => return self.set_status(e),
                    },
                },
                ShellMode::Insert | ShellMode::Append => match run(cmd, None) {
                    Ok(out) => out,
                    Err(e) => return self.set_status(e),
                },
            };
            outputs.push(fit(out, text));
        }
        if mode != ShellMode::Pipe {
            // An insertion is an empty span at one end, and selects what
            // went in.
            for span in &mut spans {
                let at = if mode == ShellMode::Insert {
                    span.from
                } else {
                    span.to
                };
                *span = Span {
                    from: at,
                    to: at,
                    backward: false,
                    caret: false,
                };
            }
        }
        self.replace_spans(&spans, &outputs);
        self.doc_mut().commit_undo_group();
    }
}

#[cfg(test)]
mod tests {
    use super::{fit, run_within};
    use crate::editor::tests::{editor_with, press};
    use crate::keymap::Key;
    use std::time::{Duration, Instant};

    /// Type `line` at the prompt that is open and press Enter.
    fn submit(editor: &mut crate::editor::Editor, line: &str) {
        for c in line.chars() {
            editor.handle_key(Key::char(c));
        }
        press(editor, "<enter>");
    }

    fn text(editor: &crate::editor::Editor) -> String {
        editor.doc().text.to_string()
    }

    fn selected(editor: &crate::editor::Editor) -> String {
        let doc = editor.doc();
        let (a, c) = (doc.anchor, doc.cursor);
        doc.text.slice(a.min(c)..a.max(c)).to_string()
    }

    #[test]
    fn output_keeps_a_line_break_only_where_the_input_had_one() {
        assert_eq!(fit("x\n".into(), "abc"), "x");
        assert_eq!(fit("x\n".into(), "abc\n"), "x\n");
        assert_eq!(fit("x".into(), "abc\n"), "x");
    }

    #[test]
    fn pipe_replaces_the_selection_with_the_output() {
        let mut editor = editor_with("c\nb\na\nrest");
        press(&mut editor, "V j j |");
        assert_eq!(editor.command_line, "pipe ");
        submit(&mut editor, "sort");
        assert_eq!(text(&editor), "a\nb\nc\nrest");
        assert_eq!(selected(&editor), "a\nb\nc\n", "the output is selected");
        press(&mut editor, "u");
        assert_eq!(text(&editor), "c\nb\na\nrest", "one undo step");
    }

    #[test]
    fn pipe_runs_at_every_selection_and_a_caret_pipes_its_line() {
        let mut editor = editor_with("foo bar foo");
        press(&mut editor, "ga s foo <enter> |");
        submit(&mut editor, "tr a-z A-Z");
        assert_eq!(text(&editor), "FOO bar FOO");

        let mut editor = editor_with("one\ntwo\n");
        press(&mut editor, "j :");
        submit(&mut editor, "pipe rev");
        assert_eq!(text(&editor), "one\nowt\n");
    }

    #[test]
    fn a_failing_command_changes_nothing() {
        let mut editor = editor_with("keep me");
        press(&mut editor, ":");
        submit(&mut editor, "pipe echo oops >&2; exit 3");
        assert_eq!(text(&editor), "keep me");
        assert_eq!(editor.status, "oops");
        press(&mut editor, ":");
        submit(&mut editor, "pipe");
        assert!(editor.status.starts_with("Usage"));
    }

    #[test]
    fn insert_and_append_output_go_at_each_end() {
        let mut editor = editor_with("a b");
        press(&mut editor, "!");
        submit(&mut editor, "echo x");
        assert_eq!(text(&editor), "xa b");
        assert_eq!(selected(&editor), "x");
        let mut editor = editor_with("a b");
        press(&mut editor, "w A-!");
        submit(&mut editor, "printf '[]'");
        assert_eq!(text(&editor), "a []b");
    }

    /// `sh` exits at once, but the job it put in the background holds the
    /// output pipe open. The editor must not wait on that job, and stopping
    /// the command must stop the job too.
    #[test]
    fn a_background_job_holding_the_output_cannot_hang_the_editor() {
        let pidfile = std::env::temp_dir().join(format!("crow-shell-bg-{}", std::process::id()));
        let cmd = format!("sleep 30 & echo $! > '{}'; echo started", pidfile.display());
        let started = Instant::now();
        let result = run_within(&cmd, None, Duration::from_millis(500));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "returned at the deadline"
        );
        assert!(result.is_err(), "{result:?}");

        let pid: libc::pid_t = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let _ = std::fs::remove_file(&pidfile);
        // Killed with its group. The orphan is reaped by init, not by us:
        // give that a moment before calling it still alive.
        let gone = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            let probe = unsafe { libc::kill(pid, 0) };
            probe != 0
        });
        assert!(gone, "the background sleep was left running");
    }

    #[test]
    fn a_command_that_outlives_the_timeout_is_stopped() {
        let started = Instant::now();
        let result = run_within("sleep 30", None, Duration::from_millis(300));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(result.unwrap_err().contains("still running"));
    }
}

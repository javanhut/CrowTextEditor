mod commands;
mod config;
mod deps;
mod document;
mod editor;
mod editorconfig;
mod filetree;
mod keymap;
mod lsp;
mod markdown;
mod picker;
mod position;
mod search;
mod syntax;
mod terminal;
mod textobj;
mod theme;
mod transaction;
mod ui;
mod vcs;
mod vt;

use std::io::{stdout, BufWriter, Write};
use std::panic;
use std::path::PathBuf;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, Event,
};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::{cursor, execute};
use terminal::Wake;

use editor::Editor;
use keymap::Key;

const HELP: &str = "\
crow — a selection-first modal terminal text editor

USAGE:
    crow [FILE]...

KEYS (normal mode):
    h j k l      move            i a I A o O   insert
    w b e        select word     d/x cut, c/y copy, S change, p/P paste
    dd           delete line (into the register, so p pastes it)
    V v ;        select lines, extend mode,   collapse selection
    C-v          block: motions stretch a rectangle, then i a I A d c gc hit every line
    C A-C  ,     add cursor below/above, drop  extra cursors
    A-o          expand selection to syntax node
    mi( ma\"     select inside/around an object (w W p f t a c too)
    md( mr([     delete / replace the surrounding pair
    .  q{r} @{r} repeat the last change; record a macro, play it
    / n N        regex search    s  \"x        select all matches, register
    A-s A-S      split selections into lines / on a regex
    A-k A-K & _  keep/drop selections matching a regex, align, trim
    C-w v/s/w/q  split side-by-side/stacked,   cycle, close window
    0 ^ $        line ends       u  C-r        undo, redo
    gg G  42gg   file ends, jump to line       :w :q :wq  write, quit
    C-o C-i      jump back / forward           C-d C-u   half page
    ]d [d  ]g [g next/prev diagnostic, next/prev change since the seal
    gd gr K gl   goto definition, references, hover, diagnostic in full
    space a R    code actions, rename symbol   C-space  LSP complete (insert)
    space s s S  symbols here / across the project;  space x  diagnostics
    gc  ms(      comment lines, surround selection
    (the mouse)  click to place the cursor, drag to select, wheel to scroll
    space m  :md   live GitHub-style markdown preview beside the buffer
    space t  :term shell in a split below; C-\\ C-n for normal mode there
    space e      file tree sidebar             (typing pops word completion)
    space c/f/d/T  command palette, find file, browse dir, themes

    Motions select the text they cross; d/c/y act on the selection.
    Every motion, edit, and inserted keystroke applies at every cursor.
    A count may prefix most commands: 3x, 10d, 5C.

    Long lines soft-wrap by default; :wrap turns that off.

CONFIG:
    ~/.config/crow/crow.toml — theme, options, keybindings, language
    servers. Created with comments on first run; :config opens it and
    :config! reloads it without a restart (an edited [lsp] section
    restarts your language servers). :theme <name> switches themes live.
";

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{HELP}");
        return Ok(());
    }

    let paths: Vec<PathBuf> = args.into_iter().map(PathBuf::from).collect();
    let cfg = config::load();
    config::apply(&cfg);
    let size = crossterm::terminal::size()?;
    let mut editor = Editor::new(paths, size, &cfg)?;

    install_panic_hook();
    setup_terminal()?;

    let result = run(&mut editor);

    // Give the terminal back first: hanging up on the shell and killing and
    // reaping the language servers is the last thing `:q` does, and nobody
    // should watch it happen.
    restore_terminal()?;
    editor.close_terminal();
    editor.shutdown_lsps();
    editor.cleanup_on_exit();
    result
}

/// How many queued events one iteration will absorb before it has to draw.
/// Key repeat can outrun the renderer indefinitely; without a ceiling the
/// screen would never update while a key is held.
const MAX_BURST: usize = 512;

/// How long typing has to pause before the buffer is recolored. Short enough
/// that a keyword lights up as you finish the word, long enough that a full
/// reparse never lands between two keystrokes.
const REPARSE_GAP: Duration = Duration::from_millis(20);

/// How long an idle loop blocks waiting for input. The ceiling on how late a
/// language-server message can show up.
const IDLE_POLL: Duration = Duration::from_millis(100);

fn run(editor: &mut Editor) -> std::io::Result<()> {
    // A frame is tens of kilobytes of escape sequences. Bare `stdout()` is
    // line-buffered, so it turns that into a syscall every kilobyte or so;
    // one big buffer makes it a single write.
    let mut out = BufWriter::with_capacity(1 << 20, stdout());
    // Repaint only when state actually changed; redrawing the whole screen
    // on every idle poll tick is what made the cursor and text flicker.
    let mut dirty = true;

    // Keys and shell output arrive on one channel, so the loop can sleep on
    // both at once: a byte from the pty wakes it as promptly as a keypress.
    let rx = editor
        .wake_rx
        .take()
        .expect("the wake channel is taken once");
    let tx = editor.wake_tx.clone();
    std::thread::spawn(move || {
        while let Ok(ev) = event::read() {
            if tx.send(Wake::Input(ev)).is_err() {
                break;
            }
        }
    });

    loop {
        // Drain everything already queued before drawing anything. Key
        // repeat and fast typing arrive as a burst, and rendering (plus
        // reparsing, plus syncing the language server) once per key in that
        // burst is what makes the editor lag a whole word behind the keyboard.
        let mut burst = 0;
        while burst < MAX_BURST {
            let Ok(wake) = rx.try_recv() else {
                break;
            };
            apply(editor, wake);
            dirty = true;
            burst += 1;
            if editor.should_quit {
                break;
            }
        }

        if editor.lsp_tick() {
            dirty = true;
        }
        if editor.install_tick() {
            dirty = true;
        }
        if editor.deps_tick() {
            dirty = true;
        }
        if editor.terminal_tick() {
            dirty = true;
        }
        if editor.watch_tick() {
            dirty = true;
        }
        if editor.picker_tick() {
            dirty = true;
        }

        if editor.should_quit {
            break;
        }

        // A from-scratch parse (a file just opened, or renamed onto a new
        // language) waits for a gap in typing: it is a whole-file tree-sitter
        // pass. Edits don't come through here; they reparse incrementally as
        // they are applied (`Document::edit_syntax`).
        let reparse_due = editor.needs_reparse();
        if reparse_due && editor.idle_for(REPARSE_GAP) {
            editor.settle();
            dirty = true;
        }

        if dirty {
            editor.use_buffer_settings();
            editor.ensure_cursor_visible();
            // Spans are collected for the lines about to be drawn, not for the
            // whole file: the reparse above maintains the tree, this turns the
            // visible part of it into colors.
            editor.refresh_highlights();
            editor.refresh_preview();
            editor.refresh_terminal();
            ui::render(editor, &mut out)?;
            dirty = false;
        }

        // Up to date and nothing queued: wait for input instead of spinning,
        // but wake up regularly so language-server messages arriving while
        // idle still get drained and drawn — and sooner when a recolor is owed.
        let wait = if reparse_due { REPARSE_GAP } else { IDLE_POLL };
        match rx.recv_timeout(wait) {
            Ok(wake) => {
                apply(editor, wake);
                dirty = true;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    Ok(())
}

/// Feed one wake-up to the editor.
fn apply(editor: &mut Editor, wake: Wake) {
    editor.use_buffer_settings();
    match wake {
        Wake::Input(Event::Key(ev)) => {
            if let Some(key) = Key::from_crossterm(ev) {
                editor.handle_key(key);
            }
        }
        Wake::Input(Event::Paste(text)) => editor.handle_paste(&text),
        Wake::Input(Event::Resize(cols, rows)) => editor.size = (cols, rows),
        Wake::Input(Event::Mouse(ev)) => editor.handle_mouse(ev),
        // Coming back to crow from elsewhere: files may have changed.
        Wake::Input(Event::FocusGained) => editor.external_change_hint(),
        Wake::Input(_) => {}
        Wake::Pty(generation, bytes) => editor.terminal_output(generation, &bytes),
        Wake::Refresh => {}
    }
}

fn setup_terminal() -> std::io::Result<()> {
    enable_raw_mode()?;
    execute!(
        stdout(),
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableFocusChange,
        cursor::Hide
    )?;
    ui::set_mouse_capture(config::mouse());
    Ok(())
}

fn restore_terminal() -> std::io::Result<()> {
    let mut out = stdout();
    let _ = execute!(
        out,
        cursor::SetCursorStyle::DefaultUserShape,
        cursor::Show,
        DisableMouseCapture,
        DisableFocusChange,
        DisableBracketedPaste,
        LeaveAlternateScreen
    );
    let _ = out.flush();
    disable_raw_mode()
}

/// A panic in raw mode leaves the terminal unusable — no echo, no line
/// discipline, and the panic message smeared across the alternate screen. Put
/// the terminal back before the default hook prints anything.
fn install_panic_hook() {
    let default_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let _ = restore_terminal();
        default_hook(info);
    }));
}

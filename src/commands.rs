//! Every editor action is a named value, not an arm of a `match`.
//!
//! Commands are `&'static` so a keymap can hold references to them without
//! borrowing the editor, and so bindings can be looked up by name — which is
//! what a config file will need.

use crate::config::tab_width;
use crate::document::Document;
use crate::editor::shell::ShellMode;
use crate::editor::{selections, CharWait, Editor, Mode, SelectPrompt};
use crate::position::{self, CharClass};
use crate::transaction::Transaction;
use unicode_segmentation::UnicodeSegmentation;

pub struct Command {
    pub name: &'static str,
    pub func: fn(&mut Editor),
    pub doc: &'static str,
}

pub fn find(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|c| c.name == name)
}

macro_rules! commands {
    ($($name:ident => $doc:literal),* $(,)?) => {
        pub static COMMANDS: &[Command] = &[
            $(Command { name: stringify!($name), func: $name, doc: $doc },)*
        ];
    };
}

commands! {
    move_left => "move one character left, wrapping to the previous line",
    move_right => "move one character right, wrapping to the next line",
    move_up => "move one line up",
    move_down => "move one line down",
    move_line_start => "move to the start of the line",
    move_line_first_nonblank => "move to the first non-blank character",
    move_line_end => "move to the end of the line",
    select_word_next => "select to the start of the next word",
    select_word_prev => "select back to the start of the previous word",
    select_word_end => "select through the end of the current word",
    select_long_word_next => "select to the start of the next WORD (words split only by whitespace)",
    select_long_word_prev => "select back to the start of the previous WORD",
    select_long_word_end => "select through the end of the current WORD",
    find_next_char => "select through the next given character on the line — f then the char",
    till_next_char => "select up to the next given character on the line — t then the char",
    find_prev_char => "select back through the previous given character on the line — F then the char",
    till_prev_char => "select back up to the previous given character on the line — T then the char",
    repeat_find => "repeat the last f / t / F / T from the cursor",
    select_all => "select the whole buffer",
    flip_selections => "swap each selection's anchor and cursor, to grow it from the other end",
    search_selection => "search for the selection, or the word under the cursor, and jump to the next match",
    select_line => "select the current line; repeat to extend",
    visual_line => "line mode: select the line, then j/k and other motions extend by whole lines",
    expand_selection => "expand the selection to the enclosing syntax node",
    collapse_selection => "collapse the selection to the cursor",
    add_cursor_below => "add a cursor on the next line",
    add_cursor_above => "add a cursor on the previous line",
    remove_extra_cursors => "keep only the primary cursor",
    goto_definition => "jump to the definition under the cursor (LSP)",
    goto_implementation => "jump to what implements the trait, interface or method under the cursor (LSP)",
    goto_type_definition => "jump to the definition of the type of what is under the cursor (LSP)",
    goto_references => "list every reference to the symbol under the cursor (LSP)",
    code_action => "quick fixes and refactors for the selection or line (LSP)",
    rename => "rename the symbol under the cursor across the project (LSP, :rename)",
    document_symbols => "pick a symbol in this buffer to jump to (LSP)",
    workspace_symbols => "search symbols across the project (LSP)",
    diagnostics => "list every diagnostic in every file",
    diagnostic_detail => "show the cursor line's diagnostics in full, compiler suggestions included",
    next_diagnostic => "jump to the next diagnostic in this buffer",
    prev_diagnostic => "jump to the previous diagnostic in this buffer",
    next_change => "jump to the next change since the last ivaldi seal",
    prev_change => "jump to the previous change since the last ivaldi seal",
    jump_back => "go back to where the last jump came from (C-o)",
    jump_forward => "go forward again through the jumplist (C-i / Tab)",
    repeat_last_change => "repeat the last change at the cursor (.)",
    macro_record => "q then a register records a macro; q again stops",
    macro_play => "@ then a register plays that macro (@@ the last one)",
    select_inside => "select inside an object — mi then ( [ { < \" ' ` w W p f t a c",
    select_around => "select around an object — ma then ( [ { < \" ' ` w W p f t a c",
    surround_delete => "delete the surrounding pair — md then the pair",
    surround_replace => "replace the surrounding pair — mr, the old pair, then the new",
    split_selection_lines => "split the selections into one per line",
    split_selection => "split the selections on a regex",
    keep_selections => "keep only the selections matching a regex",
    remove_selections => "drop the selections matching a regex",
    align_selections => "line the selections up in one column with spaces",
    rotate_selections_forward => "make the next selection the primary one",
    rotate_selections_backward => "make the previous selection the primary one",
    trim_selections => "trim whitespace off both ends of every selection",
    hover => "pop up docs and examples for the symbol under the cursor (LSP)",
    complete => "open the completion menu (LSP)",
    command_palette => "fuzzy-pick any command by name",
    find_files => "fuzzy-find a file under the current directory",
    grep_text => "search file contents across the project",
    recent_files => "reopen a recently opened file",
    file_explorer => "browse the current directory in a picker",
    tree_toggle => "toggle the file tree sidebar",
    toggle_hidden => "show or hide dotfiles and build dirs in the tree, finder, and grep",
    focus_left => "focus the window to the left, or the open file tree",
    focus_right => "focus the window to the right",
    focus_down => "focus the window below",
    focus_up => "focus the window above",
    theme_picker => "pick a theme with live preview",
    search => "search forward, selecting the match",
    select_matches => "select every match of a pattern",
    search_next => "select the next match of the last search",
    search_prev => "select the previous match of the last search",
    goto_file_start => "move to the first line, or with a count to that line",
    goto_file_end => "move to the last line, or with a count to that line",
    goto_matching_bracket => "jump to the bracket matching the one under the cursor (%)",
    extend_mode => "toggle extending selections with every motion",
    block_mode => "toggle block mode: motions stretch a rectangle, one selection per line (C-v)",
    half_page_down => "scroll down half a screen",
    half_page_up => "scroll up half a screen",
    page_down => "scroll down a screen",
    page_up => "scroll up a screen",

    insert_mode => "insert before the cursor",
    insert_at_line_start => "insert at the first non-blank character",
    append => "insert after the cursor",
    append_at_line_end => "insert at the end of the line",
    open_below => "open a new line below and insert",
    open_above => "open a new line above and insert",
    normal_mode => "return to normal mode",
    command_mode => "enter a command",

    delete_selection => "delete the selection, or the character under the cursor",
    change_selection => "delete the selection and insert",
    copy => "copy the selection to the register",
    change_line => "change the current line: cut its text, keep its indent, and insert (cc)",
    copy_line => "copy the current line to the register (yy)",
    paste_after => "paste the register after the cursor",
    paste_before => "paste the register before the cursor",
    delete_char => "delete the character under the cursor",
    delete_line => "delete the current line into the register (dd, xx; also right after a motion or a search)",
    delete_to_line_end => "delete to the end of the line",
    join_lines => "join this line with the next",
    move_lines_down => "move the selected lines down one, past the line below (Alt-Down)",
    move_lines_up => "move the selected lines up one, past the line above (Alt-Up)",
    shell_pipe => "pipe each selection (or the cursor line) through a shell command, replacing it with the output (|)",
    shell_insert_output => "insert a shell command's output before each selection (!)",
    shell_append_output => "insert a shell command's output after each selection (A-!)",
    replace_char => "replace every selected character with the next one typed — r then the char",
    switch_case => "swap the case of the selection, or of the character under the cursor",
    lowercase => "lowercase the selection, or the character under the cursor",
    uppercase => "uppercase the selection, or the character under the cursor",
    indent => "indent the selected lines one level (3> for three)",
    dedent => "outdent the selected lines one level (3< for three)",
    undo => "undo the last change",
    redo => "redo the last undone change",

    insert_newline => "insert a line break",
    insert_tab => "insert a tab",
    delete_backward => "delete the character before the cursor",
    delete_forward => "delete the character under the cursor",
    delete_word_backward => "delete the word before the cursor; at a line start, join the lines (insert C-w)",
    delete_to_line_start => "delete back to the indent, then to the line start (insert C-u)",
    insert_register => "insert the contents of a register — C-r then the register, \" for the unnamed one",

    format_buffer => "run the file's formatter over the buffer (:fmt)",
    dep_upgrade => "rewrite this line's dependency to its latest version (package manifests)",
    next_buffer => "switch to the next buffer",
    prev_buffer => "switch to the previous buffer",
    toggle_comment => "comment or uncomment the selected lines (gc)",
    surround => "wrap the selection in a bracket or quote — ms then the character",
    toggle_wrap => "turn soft wrapping of long lines on or off (:wrap)",
    buffers => "pick an open buffer to switch to; unsaved ones are marked ●",
    show_change => "show what the change at the cursor replaced since the last ivaldi seal",
    increment => "add the count to the number or date at or after the cursor (C-a)",
    decrement => "subtract the count from the number or date at or after the cursor (C-x)",
    toggle_fold => "fold the block at the cursor, or open the fold it heads (za)",
    unfold_all => "open every fold in the buffer (zR)",
    markdown_preview => "render this buffer as markdown in a live split (:md)",
    path_to_terminal => "type this file's path, quoted, at the shell's prompt without running anything",
    terminal => "open a shell in a split below; again to jump to it, or hide it (:term)",
    split_vertical => "split the window side by side",
    split_horizontal => "split the window stacked",
    next_window => "focus the next window",
    save => "write the buffer to disk",
    quit => "close the window, or the editor with the last one",
}

/// Keys that act on the whole line when pressed twice with nothing selected,
/// or with only a search match selected.
/// `handle_key` arms them by character rather than through the keymap, so this
/// is also where `:help` gets their keys column.
pub static LINE_OPS: &[(char, &str)] = &[
    ('d', "delete_line"),
    ('x', "delete_line"),
    ('c', "change_line"),
    ('y', "copy_line"),
];

/// The doubled keys bound to `name`, e.g. `"dd  xx"` — empty if it has none.
fn line_op_keys(name: &str) -> String {
    LINE_OPS
        .iter()
        .filter(|(_, cmd)| *cmd == name)
        .map(|(c, _)| format!("{c}{c}"))
        .collect::<Vec<_>>()
        .join("  ")
}

/// One row of the `:help` window.
pub enum HelpLine {
    Header(&'static str),
    Entry {
        keys: String,
        name: String,
        doc: String,
    },
}

/// The `:help` window's rows: the `:` commands, then every named command
/// with its live key binding.
pub fn help_lines(keymap: &crate::keymap::KeyTrie) -> Vec<HelpLine> {
    let mut out = vec![HelpLine::Header("Command line — press :")];
    for (cmd, doc) in [
        (":w [path]", "write the buffer (:write; to a path if given)"),
        (":wa", "write every modified buffer"),
        (":q  :q!", "close the window / quit without saving"),
        (":wq  :x", "write, then quit"),
        (":e <file>", "open a file (:edit)"),
        (":e!", "reload this buffer from disk, as one undoable edit"),
        (
            ":rename <name>",
            "rename the symbol under the cursor across the project (LSP; <space> R prefills it)",
        ),
        (
            ":recover  :recover!",
            "restore the unsaved changes in this buffer's swap file, or discard it",
        ),
        (":fmt", "run the file's formatter over the buffer"),
        (
            ":install <x>",
            "install the tool for a name or extension (:lsp-install <ext> for servers)",
        ),
        (
            ":lsp-restart",
            "restart the language servers, after a crash or a change they missed",
        ),
        (":bn  :bp", "next / previous buffer"),
        (":md", "live markdown preview beside the buffer; again to close"),
        (":term", "a shell in a split below; again to jump to it, or hide it"),
        (":theme [name]", "list themes, or switch to one"),
        (
            ":config  :config!",
            "edit crow.toml / reload it (restarts language servers if [lsp] changed)",
        ),
        (":<number>", "jump to that line"),
        (
            ":%s/pat/repl/g",
            "substitute: % = whole buffer (else the cursor line), g = every match (else first per line), i = ignore case",
        ),
        (":help  :h", "this window"),
        (":<command>", "run any command below by name"),
    ] {
        out.push(HelpLine::Entry {
            keys: cmd.to_string(),
            name: String::new(),
            doc: doc.to_string(),
        });
    }
    out.push(HelpLine::Header(
        "Terminal — <space> t / :term opens a shell below; keys go to it",
    ));
    for (keys, doc) in [
        ("C-\\ C-n  C-w N", "normal mode in the terminal window: j/k, C-u/C-d, gg/G scroll its history"),
        ("i  a", "back into the shell from normal mode"),
        ("C-w h/j/k/l", "straight from the shell: focus the window beside it (C-w : for a command, C-w . sends C-w)"),
        ("C-w p", "type the path of the file above at the prompt, quoted; <space> p does it from the file. Enter is yours"),
        ("<space> t  :q", "hide the terminal; the shell keeps running, and the next <space> t brings it back"),
        ("exit", "in the shell: closes the terminal for good"),
    ] {
        out.push(HelpLine::Entry {
            keys: keys.to_string(),
            name: String::new(),
            doc: doc.to_string(),
        });
    }
    out.push(HelpLine::Header(
        "Commands — also in the palette (<space> c)",
    ));
    for c in COMMANDS {
        out.push(HelpLine::Entry {
            keys: keymap
                .binding_of(c.name)
                .unwrap_or_else(|| line_op_keys(c.name)),
            name: c.name.to_string(),
            doc: c.doc.to_string(),
        });
    }
    out
}

/// Commands that run once per cursor when extra cursors exist.
///
/// `handle_key` swaps each extra selection into the primary slot, runs the
/// command, and swaps it back; `Document::apply` remaps every other cursor
/// through each edit's transaction, so per-cursor edits compose correctly.
/// Everything else (scrolling, buffers, undo, save…) runs once.
pub static PER_CURSOR: &[&str] = &[
    "move_left",
    "move_right",
    "move_up",
    "move_down",
    "move_line_start",
    "move_line_first_nonblank",
    "move_line_end",
    "goto_file_start",
    "goto_file_end",
    "goto_matching_bracket",
    "select_word_next",
    "select_word_prev",
    "select_word_end",
    "select_long_word_next",
    "select_long_word_prev",
    "select_long_word_end",
    "select_line",
    "visual_line",
    "expand_selection",
    "delete_selection",
    "change_selection",
    "copy",
    "paste_after",
    "paste_before",
    "delete_backward",
    "delete_forward",
    "delete_word_backward",
    "delete_to_line_start",
    "increment",
    "decrement",
    // Where insert mode starts is each cursor's own business too.
    "append",
    "insert_at_line_start",
    "append_at_line_end",
];

// ---- motions ---------------------------------------------------------------

fn move_left(editor: &mut Editor) {
    let count = editor.take_count();
    let past_end = editor.mode == Mode::Insert;
    let doc = editor.doc_mut();
    for _ in 0..count {
        if doc.cursor == 0 {
            break;
        }
        // Stepping left off the start of a line lands on the previous line's
        // newline; clamp_cursor pulls that back onto the line's last char
        // (in normal mode) or leaves it at the line end (in insert mode).
        doc.cursor = position::prev_grapheme_boundary(doc.text.slice(..), doc.cursor);
        doc.clamp_cursor(past_end);
    }
    doc.goal_col = None;
}

fn move_right(editor: &mut Editor) {
    let count = editor.take_count();
    let past_end = editor.mode == Mode::Insert;
    let doc = editor.doc_mut();
    for _ in 0..count {
        let line = doc.cursor_line();
        let next = position::next_grapheme_boundary(doc.text.slice(..), doc.cursor);
        if !past_end && next == doc.line_end(line) && line + 1 < doc.line_count() {
            // Normal mode can't sit on the newline: stepping right off the
            // line's last char crosses onto the next line's first char.
            doc.cursor = doc.line_start(line + 1);
        } else {
            doc.cursor = next;
            doc.clamp_cursor(past_end);
        }
    }
    doc.goal_col = None;
}

fn move_vertical(doc: &mut Document, delta: isize, past_end: bool) {
    let (line, display_col) = doc.cursor_display();
    let goal = doc.goal_col.unwrap_or(display_col);

    let last = doc.line_count().saturating_sub(1);
    // A closed fold is one line to step over, not many to step through.
    let mut target = line;
    for _ in 0..delta.unsigned_abs() {
        let next = if delta > 0 {
            doc.next_line(target)
        } else {
            doc.prev_line(target)
        };
        if next > last || next == target {
            break;
        }
        target = next;
    }

    let offset = position::display_col_to_char(doc.line(target), goal, tab_width());
    doc.cursor = doc.line_start(target) + offset;
    doc.clamp_cursor(past_end);
    doc.goal_col = Some(goal);
}

fn move_up(editor: &mut Editor) {
    let count = editor.take_count() as isize;
    let past_end = editor.mode == Mode::Insert;
    move_vertical(editor.doc_mut(), -count, past_end);
}

fn move_down(editor: &mut Editor) {
    let count = editor.take_count() as isize;
    let past_end = editor.mode == Mode::Insert;
    move_vertical(editor.doc_mut(), count, past_end);
}

fn move_line_start(editor: &mut Editor) {
    let doc = editor.doc_mut();
    doc.cursor = doc.line_start(doc.cursor_line());
    doc.goal_col = None;
}

fn move_line_first_nonblank(editor: &mut Editor) {
    let doc = editor.doc_mut();
    let line = doc.cursor_line();
    let start = doc.line_start(line);
    let len = doc.line_len(line);
    let slice = doc.line(line);

    let mut offset = 0;
    while offset < len && slice.char(offset).is_whitespace() {
        offset += 1;
    }
    doc.cursor = start + offset.min(len.saturating_sub(1));
    doc.goal_col = None;
}

fn move_line_end(editor: &mut Editor) {
    let past_end = editor.mode == Mode::Insert;
    let doc = editor.doc_mut();
    let line = doc.cursor_line();
    doc.cursor = doc.line_end(line);
    doc.clamp_cursor(past_end);
    doc.goal_col = None;
}

fn goto_matching_bracket(editor: &mut Editor) {
    let doc = editor.doc_mut();
    if let Some(pos) = position::matching_bracket(doc.text.slice(..), doc.cursor) {
        doc.cursor = pos;
        doc.clamp_cursor(false);
        doc.goal_col = None;
    }
}

// ---- selection -------------------------------------------------------------
//
// The Helix model, not the vim model: motions select the text they cross, and
// d/c/y act on the selection. What you are about to change is always on
// screen — there is no operator-pending state to hold in your head.
//
// The selection is `anchor..cursor`, half-open at whichever end is greater.
// Selecting commands set `editor.keep_selection`; any command that doesn't is
// collapsed by `handle_key` afterwards, so plain motions clear the selection.

fn block_mode(editor: &mut Editor) {
    editor.toggle_block();
}

fn extend_mode(editor: &mut Editor) {
    editor.keep_selection = true;
    if editor.extend {
        editor.collapse_to_heads();
        editor.extend = false;
        return;
    }
    editor.extend = true;

    // Entering SELECT selects the complete grapheme under every caret, as
    // drawn, so `wv` starts where the caret is and not one past it. Apart
    // from being visible immediately, this prevents d/x/c from mistaking `v`
    // for an empty selection and arming their doubled line operation.
    editor.map_selections(|t, sel| {
        let h = selections::head(t, sel);
        (h, position::next_grapheme_boundary(t, h))
    });
}

// Outside `v`, w/b/e select one word from the caret, Helix-style: a caret on
// the word's edge steps over it first, so repeating walks word by word. In
// `v` they are vim's motions, and `motion_end` keeps the head inclusive.

/// Where a word selection starts: the caret, or the character after it when
/// the caret sits on the last character of a word.
fn step_off_edge(doc: &Document, head: usize, forward: bool, big: bool) -> usize {
    let len = doc.text.len_chars();
    let class = |p: usize| class_at(doc, p, big);
    if forward && head + 1 < len && class(head) != class(head + 1) {
        head + 1
    } else if !forward && head > 0 && head < len && class(head - 1) != class(head) {
        head - 1
    } else {
        head
    }
}

fn select_word_next(editor: &mut Editor) {
    word_next(editor, false);
}

fn select_word_prev(editor: &mut Editor) {
    word_prev(editor, false);
}

fn select_word_end(editor: &mut Editor) {
    word_end_motion(editor, false);
}

// W/B/E: the same, over WORDs — runs of anything but whitespace, so
// `foo.bar(x)` is one of them.

fn select_long_word_next(editor: &mut Editor) {
    word_next(editor, true);
}

fn select_long_word_prev(editor: &mut Editor) {
    word_prev(editor, true);
}

fn select_long_word_end(editor: &mut Editor) {
    word_end_motion(editor, true);
}

fn word_next(editor: &mut Editor, big: bool) {
    let count = editor.take_count();
    editor.keep_selection = true;
    let extend = editor.extend;
    let doc = editor.doc_mut();
    for _ in 0..count {
        if extend {
            doc.cursor = next_word_start(doc, doc.cursor, big);
        } else {
            let head = selections::head(doc.text.slice(..), (doc.anchor, doc.cursor));
            doc.anchor = step_off_edge(doc, head, true, big);
            doc.cursor = next_word_start(doc, doc.anchor, big);
        }
    }
    doc.goal_col = None;
}

fn word_prev(editor: &mut Editor, big: bool) {
    let count = editor.take_count();
    editor.keep_selection = true;
    let extend = editor.extend;
    let doc = editor.doc_mut();
    for _ in 0..count {
        if extend {
            doc.cursor = prev_word_start(doc, doc.cursor, big);
        } else {
            // Backward: the caret is the cursor, the anchor is half-open.
            let start = step_off_edge(doc, doc.cursor, false, big);
            doc.anchor = position::next_grapheme_boundary(doc.text.slice(..), start);
            doc.cursor = prev_word_start(doc, doc.anchor, big);
        }
    }
    doc.goal_col = None;
}

fn word_end_motion(editor: &mut Editor, big: bool) {
    let count = editor.take_count();
    editor.keep_selection = true;
    let extend = editor.extend;
    let doc = editor.doc_mut();
    for _ in 0..count {
        if extend {
            doc.cursor = word_end(doc, doc.cursor, big);
        } else {
            let head = selections::head(doc.text.slice(..), (doc.anchor, doc.cursor));
            doc.anchor = step_off_edge(doc, head, true, big);
            // word_end looks from the next char; from anchor - 1 it can end
            // on the anchor itself, a one-letter word.
            let end = if doc.anchor == 0 {
                word_end(doc, 0, big)
            } else {
                word_end(doc, doc.anchor - 1, big)
            };
            doc.cursor = (end + 1).min(doc.text.len_chars());
        }
    }
    doc.goal_col = None;
}

fn select_line(editor: &mut Editor) {
    let count = editor.take_count();
    editor.keep_selection = true;
    let extend = editor.extend;
    let doc = editor.doc_mut();
    for _ in 0..count {
        let line = doc.cursor_line();
        let anchor_line = doc.text.char_to_line(doc.anchor.min(doc.text.len_chars()));
        // A previous `x` leaves the anchor at a line start and the cursor at
        // the start of the next line (or EOF); in that case extend downwards
        // instead of re-selecting.
        let extending = doc.anchor == doc.line_start(anchor_line)
            && doc.anchor < doc.cursor
            && (doc.cursor == doc.line_start(line) || doc.cursor == doc.text.len_chars());
        if !extending && !extend {
            doc.anchor = doc.line_start(line);
        }
        doc.cursor = if line + 1 < doc.line_count() {
            doc.line_start(line + 1)
        } else {
            doc.text.len_chars()
        };
    }
    doc.goal_col = None;
}

/// `V`: start line mode at the caret, `3V` taking three lines; in it, each
/// further `V` takes one more line down. With several cursors, every cursor
/// selects its own line as `select_line` does.
fn visual_line(editor: &mut Editor) {
    if !editor.doc().extra.is_empty() {
        return select_line(editor);
    }
    let count = editor.take_count();
    editor.keep_selection = true;
    editor.extend = false;
    let (caret, down) = match editor.linewise {
        Some((_, caret)) => (caret, count),
        None => {
            let caret = editor.caret();
            editor.linewise = Some((editor.doc().text.char_to_line(caret), caret));
            (caret, count - 1)
        }
    };
    let doc = editor.doc_mut();
    doc.cursor = caret;
    if down > 0 {
        move_vertical(doc, down as isize, false);
    }
    let caret = doc.cursor;
    editor.line_reselect(caret);
}

/// Grow the selection to the smallest syntax node strictly containing it:
/// token, expression, statement, block, item — one keypress per level.
fn expand_selection(editor: &mut Editor) {
    editor.keep_selection = true;
    editor.doc_mut().settle_syntax(); // this one reads the tree, not the spans
    let range = {
        let doc = editor.doc();
        let len = doc.text.len_chars();
        let (from, to) = {
            let a = doc.anchor.min(len);
            let c = doc.cursor.min(len);
            (a.min(c), a.max(c))
        };
        doc.syntax
            .as_ref()
            .and_then(|s| s.tree.as_ref())
            .map(|tree| {
                let b0 = doc.text.char_to_byte(from);
                let b1 = doc.text.char_to_byte(to);
                let mut node = tree.root_node().descendant_for_byte_range(b0, b1)?;
                while node.start_byte() == b0 && node.end_byte() == b1 {
                    node = node.parent()?;
                }
                Some((
                    doc.text.byte_to_char(node.start_byte()),
                    doc.text.byte_to_char(node.end_byte()),
                ))
            })
    };
    match range {
        None => editor.set_status("no syntax tree for this buffer"),
        Some(None) => {}
        Some(Some((s, e))) => {
            let doc = editor.doc_mut();
            doc.anchor = s;
            doc.cursor = e;
            doc.goal_col = None;
        }
    }
}

fn collapse_selection(editor: &mut Editor) {
    editor.collapse_to_heads();
}

fn select_all(editor: &mut Editor) {
    editor.keep_selection = true;
    let doc = editor.doc_mut();
    doc.extra.clear();
    doc.anchor = 0;
    doc.cursor = doc.text.len_chars();
    doc.goal_col = None;
}

/// `A-;`: the caret goes to the other end of every selection; what is
/// selected doesn't change.
fn flip_selections(editor: &mut Editor) {
    editor.keep_selection = true;
    editor.map_selections(|_, (a, c)| (c, a));
}

// ---- find a character on the line ------------------------------------------

fn find_next_char(editor: &mut Editor) {
    arm_find(editor, true, false, "f");
}

fn till_next_char(editor: &mut Editor) {
    arm_find(editor, true, true, "t");
}

fn find_prev_char(editor: &mut Editor) {
    arm_find(editor, false, false, "F");
}

fn till_prev_char(editor: &mut Editor) {
    arm_find(editor, false, true, "T");
}

fn arm_find(editor: &mut Editor, forward: bool, till: bool, key: &str) {
    let count = editor.take_count();
    let find = crate::editor::edits::Find { forward, till };
    await_char(editor, CharWait::Find(find, count), &format!("{key}…"));
}

fn repeat_find(editor: &mut Editor) {
    editor.repeat_find();
}

// ---- multiple cursors ------------------------------------------------------

/// What stretches `C-v`'s rectangle rather than ending it: the commands that
/// only move the cursor.
pub const BLOCK_MOTIONS: &[&str] = &[
    "move_left",
    "move_right",
    "move_up",
    "move_down",
    "move_line_start",
    "move_line_first_nonblank",
    "move_line_end",
    "select_word_next",
    "select_word_prev",
    "select_word_end",
    "select_long_word_next",
    "select_long_word_prev",
    "select_long_word_end",
    "goto_file_start",
    "goto_file_end",
    "goto_matching_bracket",
    "half_page_down",
    "half_page_up",
    "page_down",
    "page_up",
];

/// The motions that leave what they crossed selected. On the way somewhere
/// that is not a choice of text, so a doubled key after one means the line.
pub const SELECTING_MOTIONS: &[&str] = &[
    "select_word_next",
    "select_word_prev",
    "select_word_end",
    "select_long_word_next",
    "select_long_word_prev",
    "select_long_word_end",
    "repeat_find",
];

/// The commands that select on purpose, if only what was selected already.
pub const SELECTORS: &[&str] = &[
    "select_all",
    "select_line",
    "select_inside",
    "select_around",
    "select_matches",
    "flip_selections",
    "expand_selection",
    "extend_mode",
    "visual_line",
    "block_mode",
];

fn add_cursor_below(editor: &mut Editor) {
    add_cursor(editor, 1);
}

fn add_cursor_above(editor: &mut Editor) {
    add_cursor(editor, -1);
}

/// Copy the outermost selection to the adjacent line, column-for-column.
/// A selection keeps its shape only when it fits on one line; otherwise the
/// new cursor is collapsed.
fn add_cursor(editor: &mut Editor, dir: isize) {
    let count = editor.take_count();
    editor.keep_selection = true;
    let doc = editor.doc_mut();
    for _ in 0..count {
        let len = doc.text.len_chars();
        let last_line = doc.line_count().saturating_sub(1);
        let (a, c) = std::iter::once((doc.anchor, doc.cursor))
            .chain(doc.extra.iter().copied())
            .max_by_key(|&(_, c)| if dir > 0 { c as isize } else { -(c as isize) })
            .unwrap();

        let cline = doc.text.char_to_line(c.min(len)).min(last_line);
        let target = cline as isize + dir;
        if target < 0 || target as usize > last_line {
            return;
        }
        let target = target as usize;

        let col_on = |doc: &Document, line: usize, pos: usize| {
            position::char_to_display_col(doc.line(line), pos - doc.line_start(line), tab_width())
        };
        let to_target = |doc: &Document, col: usize| {
            doc.line_start(target)
                + position::display_col_to_char(doc.line(target), col, tab_width())
        };

        let new_c = to_target(doc, col_on(doc, cline, c));
        let aline = doc.text.char_to_line(a.min(len)).min(last_line);
        let new_a = if aline == cline && a != c {
            to_target(doc, col_on(doc, cline, a))
        } else {
            new_c
        };
        doc.extra.push((new_a, new_c));
        doc.dedupe_cursors();
    }
}

fn remove_extra_cursors(editor: &mut Editor) {
    editor.keep_selection = true;
    editor.doc_mut().extra.clear();
}

// ---- pickers ---------------------------------------------------------------

fn command_palette(editor: &mut Editor) {
    editor.open_picker(crate::picker::Picker::commands(&editor.keymaps.normal));
}

fn theme_picker(editor: &mut Editor) {
    editor.open_picker(crate::picker::Picker::themes());
}

fn find_files(editor: &mut Editor) {
    let root = std::env::current_dir().unwrap_or_default();
    editor.open_picker(crate::picker::Picker::files(&root));
}

fn recent_files(editor: &mut Editor) {
    editor.open_picker(crate::picker::Picker::recent());
}

fn grep_text(editor: &mut Editor) {
    let root = std::env::current_dir().unwrap_or_default();
    let wake = editor.wake_tx.clone();
    editor.open_picker(crate::picker::Picker::grep(&root, Some(wake)));
}

fn file_explorer(editor: &mut Editor) {
    let dir = std::env::current_dir().unwrap_or_default();
    editor.open_picker(crate::picker::Picker::explorer(dir));
}

fn tree_toggle(editor: &mut Editor) {
    editor.tree_toggle();
}

fn toggle_hidden(editor: &mut Editor) {
    let shown = crate::config::toggle_hidden();
    if let Some(tree) = editor.tree.as_mut() {
        tree.rebuild();
    }
    editor.set_status(if shown {
        "dotfiles shown"
    } else {
        "dotfiles hidden"
    });
}

fn focus_left(editor: &mut Editor) {
    if editor.focus_window_dir(-1, 0) {
        return;
    }
    // Leftmost window: the sidebar is next — but navigation never opens it.
    if editor.tree.is_some() {
        editor.tree_focused = true;
    }
}

fn focus_right(editor: &mut Editor) {
    editor.focus_window_dir(1, 0);
}

fn focus_down(editor: &mut Editor) {
    editor.focus_window_dir(0, 1);
}

fn focus_up(editor: &mut Editor) {
    editor.focus_window_dir(0, -1);
}

// ---- lsp -------------------------------------------------------------------

fn complete(editor: &mut Editor) {
    lsp_position_request(editor, "completion", "textDocument/completion");
}

fn goto_definition(editor: &mut Editor) {
    lsp_position_request(editor, "definition", "textDocument/definition");
}

fn goto_implementation(editor: &mut Editor) {
    lsp_position_request(editor, "implementation", "textDocument/implementation");
}

fn goto_type_definition(editor: &mut Editor) {
    lsp_position_request(editor, "type definition", "textDocument/typeDefinition");
}

fn hover(editor: &mut Editor) {
    lsp_position_request(editor, "hover", "textDocument/hover");
}

fn lsp_position_request(editor: &mut Editor, tag: &'static str, method: &str) {
    match editor.position_params() {
        // Synced first: an edit made just now moves what is under the cursor.
        Some(params) => {
            editor.lsp_request(method, params, tag);
        }
        None => editor.set_status("buffer has no file"),
    }
}

fn goto_references(editor: &mut Editor) {
    editor.find_references();
}

fn code_action(editor: &mut Editor) {
    editor.code_actions();
}

fn rename(editor: &mut Editor) {
    editor.prompt_rename();
}

fn document_symbols(editor: &mut Editor) {
    editor.document_symbols();
}

fn workspace_symbols(editor: &mut Editor) {
    editor.workspace_symbols();
}

fn diagnostics(editor: &mut Editor) {
    editor.diagnostics_picker();
}

fn diagnostic_detail(editor: &mut Editor) {
    if !editor.diagnostic_detail() {
        editor.set_status("no diagnostics on this line");
    }
}

fn next_diagnostic(editor: &mut Editor) {
    editor.goto_diagnostic(true);
}

fn prev_diagnostic(editor: &mut Editor) {
    editor.goto_diagnostic(false);
}

fn next_change(editor: &mut Editor) {
    editor.goto_change(true);
}

fn prev_change(editor: &mut Editor) {
    editor.goto_change(false);
}

// ---- jumps, repeats, macros ------------------------------------------------

fn jump_back(editor: &mut Editor) {
    editor.jump_back();
}

fn jump_forward(editor: &mut Editor) {
    editor.jump_forward();
}

fn repeat_last_change(editor: &mut Editor) {
    editor.repeat_last_change();
}

fn macro_record(editor: &mut Editor) {
    editor.macro_record();
}

fn macro_play(editor: &mut Editor) {
    editor.macro_play();
}

// ---- text objects and surround ---------------------------------------------

/// Arm a command that takes one more character. The selection is what the
/// character will act on, so it survives the keypress that only arms.
fn await_char(editor: &mut Editor, wait: CharWait, prompt: &str) {
    editor.keep_selection = true;
    editor.awaiting_char = Some(wait);
    editor.set_status(prompt);
}

fn select_inside(editor: &mut Editor) {
    await_char(
        editor,
        CharWait::Inside,
        "inside: ( [ { < \" ' ` · w word · W WORD · p paragraph · f function · t type · a argument · c comment",
    );
}

fn select_around(editor: &mut Editor) {
    await_char(
        editor,
        CharWait::Around,
        "around: ( [ { < \" ' ` · w word · W WORD · p paragraph · f function · t type · a argument · c comment",
    );
}

fn surround_delete(editor: &mut Editor) {
    await_char(
        editor,
        CharWait::SurroundDelete,
        "delete the surrounding: ( [ { < \" ' `",
    );
}

fn surround_replace(editor: &mut Editor) {
    await_char(
        editor,
        CharWait::SurroundReplace(None),
        "replace the surrounding: ( [ { < \" ' `",
    );
}

// ---- selection sets --------------------------------------------------------

fn split_selection_lines(editor: &mut Editor) {
    editor.split_selection_lines();
}

fn split_selection(editor: &mut Editor) {
    editor.open_select_prompt(SelectPrompt::Split);
}

fn keep_selections(editor: &mut Editor) {
    editor.open_select_prompt(SelectPrompt::Keep);
}

fn remove_selections(editor: &mut Editor) {
    editor.open_select_prompt(SelectPrompt::Remove);
}

fn align_selections(editor: &mut Editor) {
    editor.align_selections();
}

fn rotate_selections_forward(editor: &mut Editor) {
    editor.rotate_selections(true);
}

fn rotate_selections_backward(editor: &mut Editor) {
    editor.rotate_selections(false);
}

fn trim_selections(editor: &mut Editor) {
    editor.trim_selections();
}

// ---- search ----------------------------------------------------------------

fn search(editor: &mut Editor) {
    open_search_prompt(editor, false);
}

fn select_matches(editor: &mut Editor) {
    open_search_prompt(editor, true);
}

fn open_search_prompt(editor: &mut Editor, select_all: bool) {
    editor.keep_selection = true;
    editor.command_line.clear();
    editor.search_select = select_all;
    editor.search_origin = (editor.doc().anchor, editor.doc().cursor);
    editor.set_mode(Mode::Search);
}

fn search_next(editor: &mut Editor) {
    search_step(editor, true);
}

fn search_prev(editor: &mut Editor) {
    search_step(editor, false);
}

/// `*`: the selection, or the word under the caret, becomes the search —
/// literally, and a word only as a whole word — and the next match after it
/// is selected. Then `n`/`N` walk them and `s ⏎` selects them all.
fn search_selection(editor: &mut Editor) {
    editor.keep_selection = true;
    let doc = editor.doc();
    let len = doc.text.len_chars();
    let (a, c) = (doc.anchor.min(len), doc.cursor.min(len));
    let (pattern, after) = if a != c {
        let (s, e) = (a.min(c), a.max(c));
        let text = doc.text.slice(s..e).to_string();
        if text.contains('\n') {
            editor.set_status("* searches for a selection on one line");
            return;
        }
        (regex::escape(&text), e)
    } else {
        let word = |p: usize| p < len && position::classify(doc.text.char(p)) == CharClass::Word;
        if !word(c) {
            editor.set_status("no word under the cursor");
            return;
        }
        let mut s = c;
        while s > 0 && word(s - 1) {
            s -= 1;
        }
        let mut e = c;
        while word(e) {
            e += 1;
        }
        let text = doc.text.slice(s..e).to_string();
        (format!(r"\b{}\b", regex::escape(&text)), e)
    };
    let hit = {
        let all = crate::search::matches(&doc.text, &pattern);
        all.iter()
            .copied()
            .find(|&(p, _)| p >= after)
            .or(all.first().copied())
    };
    editor.set_status(format!("/{pattern}"));
    editor.last_search = pattern;
    if let Some((p, e)) = hit {
        editor.push_jump();
        let doc = editor.doc_mut();
        doc.extra.clear();
        doc.anchor = p;
        doc.cursor = e;
        doc.goal_col = None;
        editor.mark_passing(p);
    }
}

fn search_step(editor: &mut Editor, forward: bool) {
    if editor.last_search.is_empty() {
        editor.set_status("no previous search");
        return;
    }
    editor.keep_selection = true;
    let all = crate::search::matches(&editor.doc().text, &editor.last_search);
    let hit = if forward {
        let from = editor.doc().cursor;
        all.iter()
            .copied()
            .find(|&(p, _)| p >= from)
            .or(all.first().copied())
    } else {
        let before = editor.doc().anchor.min(editor.doc().cursor);
        all.iter()
            .rev()
            .copied()
            .find(|&(p, _)| p < before)
            .or(all.last().copied())
    };
    match hit {
        Some((p, e)) => {
            editor.push_jump();
            let doc = editor.doc_mut();
            doc.anchor = p;
            doc.cursor = e;
            doc.goal_col = None;
            editor.mark_passing(p);
        }
        None => {
            let q = editor.last_search.clone();
            editor.set_status(format!("no match: {q}"));
        }
    }
}

/// Add captured text to the register.
///
/// The first capture of a dispatch replaces the register; captures from the
/// other cursors of the same keypress accumulate, newline-separated, so a
/// multi-cursor delete can be pasted back as lines.
fn push_register(editor: &mut Editor, s: &str) {
    let fresh = editor.register_fresh;
    editor.register_fresh = false;
    let buf = match editor.active_register {
        Some(r) => editor.registers.entry(r).or_default(),
        None => &mut editor.register,
    };
    if fresh {
        buf.clear();
    }
    if !buf.is_empty() && !buf.ends_with('\n') {
        buf.push('\n');
    }
    buf.push_str(s);

    // Named registers stay inside crow; the unnamed one is what `c`, `x` and
    // `d` fill, so that is the one worth putting where other apps can see it.
    if editor.active_register.is_none() {
        let text = editor.register.clone();
        to_system_clipboard(&text);
    }
}

/// Mirror the register onto the system clipboard.
///
/// Best effort by design: a machine with none of these tools still has a
/// working editor, and a failed copy is not worth interrupting an edit over.
///
/// The platform tool comes first; with none installed, or over ssh — where
/// the tool would reach the far machine's clipboard, not the user's — the
/// text goes to the terminal as OSC 52 instead.
fn to_system_clipboard(text: &str) {
    use std::io::Write;
    use std::process::{Command, Stdio};

    const TOOLS: &[(&str, &[&str])] = &[
        ("pbcopy", &[]),
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];

    let over_ssh =
        std::env::var_os("SSH_TTY").is_some() || std::env::var_os("SSH_CONNECTION").is_some();
    if over_ssh {
        osc52_copy(text);
        return;
    }

    for (program, args) in TOOLS {
        let Ok(mut child) = Command::new(program)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue; // not installed; try the next one
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        // The pipe is closed by the drop above, so this returns immediately.
        let _ = child.wait();
        return;
    }
    osc52_copy(text);
}

/// Ask the terminal to set the clipboard: `ESC ] 52 ; c ; <base64> BEL`.
///
/// Safe to write straight to stdout: commands run between frames, and each
/// frame is flushed whole, so this never lands inside one. Terminals that
/// don't understand it ignore it.
///
/// Inside tmux it goes out twice: plain, which tmux itself acts on when it has
/// `set-clipboard on`, and wrapped for passthrough, which reaches the outer
/// terminal when tmux has `allow-passthrough on`. Either setting is enough;
/// with both, the clipboard is just set twice to the same text.
fn osc52_copy(text: &str) {
    use std::io::Write;

    // Tests press `c` constantly; don't spray escapes at the test runner.
    if cfg!(test) {
        return;
    }
    let seq = format!("\x1b]52;c;{}\x07", base64(text.as_bytes()));
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(seq.as_bytes());
    if std::env::var_os("TMUX").is_some() {
        let _ = out.write_all(tmux_passthrough(&seq).as_bytes());
    }
    let _ = out.flush();
}

/// Wrap an escape sequence so tmux hands it to the outer terminal untouched:
/// `ESC P tmux; <seq, every ESC doubled> ESC \`.
fn tmux_passthrough(seq: &str) -> String {
    format!("\x1bPtmux;{}\x1b\\", seq.replace('\x1b', "\x1b\x1b"))
}

/// Standard base64 with padding. Small enough not to be worth a crate.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.len();
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let v = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            if i <= n {
                s.push(ALPHABET[(v >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

/// The char range the next action applies to: the selection, or the character
/// under the cursor when nothing is selected.
fn selection_range(doc: &Document) -> (usize, usize) {
    let len = doc.text.len_chars();
    let a = doc.anchor.min(len);
    let c = doc.cursor.min(len);
    if a == c {
        (c, position::next_grapheme_boundary(doc.text.slice(..), c))
    } else {
        (
            position::grapheme_floor(doc.text.slice(..), a.min(c)),
            position::grapheme_ceil(doc.text.slice(..), a.max(c)),
        )
    }
}

fn delete_selection(editor: &mut Editor) {
    let count = editor.take_count();
    // A bare `d`/`x` with a single cursor never gets here: `handle_key` arms
    // the doubled line op first. With extra cursors it deletes a char each.
    let (from, to) = {
        let doc = editor.doc();
        if doc.anchor == doc.cursor {
            // Nothing selected: delete `count` graphemes, staying on this line.
            let line = doc.cursor_line();
            let mut to = doc.cursor;
            for _ in 0..count {
                to = position::next_grapheme_boundary(doc.text.slice(..), to);
            }
            (doc.cursor, to.min(doc.line_end(line)))
        } else {
            selection_range(doc)
        }
    };
    if from >= to {
        return;
    }
    let text = editor.doc().text.slice(from..to).to_string();
    push_register(editor, &text);
    editor.extend = false;
    let doc = editor.doc_mut();
    doc.delete_range(from, to);
    doc.clamp_cursor(false);
    doc.goal_col = None;
}

fn change_selection(editor: &mut Editor) {
    editor.extend = false;
    let (from, to) = selection_range(editor.doc());
    if from < to {
        let text = editor.doc().text.slice(from..to).to_string();
        push_register(editor, &text);
        editor.doc_mut().delete_range(from, to);
    }
    editor.set_mode(Mode::Insert);
}

/// Changing whole lines leaves an indented replacement line, keeping the
/// next statement separate while the user types.
pub(crate) fn change_lines(editor: &mut Editor) {
    let (from, to) = selection_range(editor.doc());
    let doc = editor.doc();
    let indent = indent_of(doc, doc.text.char_to_line(from));
    let newline = to < doc.text.len_chars() || (to > from && doc.text.char(to - 1) == '\n');
    let replacement = format!("{indent}{}", if newline { "\n" } else { "" });
    let selected = doc.text.slice(from..to).to_string();
    let tx = Transaction::change(&doc.text, [(from, to, Some(replacement))]);
    if !selected.is_empty() {
        push_register(editor, &selected);
    }
    editor.extend = false;
    editor.doc_mut().apply(tx, from + indent.chars().count());
    editor.set_mode(Mode::Insert);
}

fn copy(editor: &mut Editor) {
    editor.extend = false;
    let (from, to) = selection_range(editor.doc());
    if from >= to {
        return;
    }
    let text = editor.doc().text.slice(from..to).to_string();
    push_register(editor, &text);
    // Cursor to the selection start, so `Vcp` duplicates the current line.
    let doc = editor.doc_mut();
    doc.cursor = from;
    doc.goal_col = None;
    editor.set_status(format!("copied {} chars", to - from));
}

/// `cc` — retype the line, or `count` of them as one.
fn change_line(editor: &mut Editor) {
    let count = editor.take_count();
    let doc = editor.doc_mut();
    let line = doc.cursor_line();
    doc.anchor = doc.line_start(line);
    doc.cursor = if line + count < doc.line_count() {
        doc.line_start(line + count)
    } else {
        doc.text.len_chars()
    };
    change_lines(editor);
}

/// `yy` — the whole line into the register, cursor left where it was.
fn copy_line(editor: &mut Editor) {
    let at = editor.doc().cursor;
    select_line(editor);
    copy(editor);
    let doc = editor.doc_mut();
    doc.cursor = at.min(doc.text.len_chars());
    doc.anchor = doc.cursor;
}

// A register ending in a newline came from a line selection and pastes linewise.
// ---- rewriting selections in place -----------------------------------------

fn replace_char(editor: &mut Editor) {
    await_char(editor, CharWait::Replace, "replace with…");
}

fn switch_case(editor: &mut Editor) {
    editor.rewrite_selections(|s| {
        s.chars()
            .flat_map(|c| -> Box<dyn Iterator<Item = char>> {
                if c.is_lowercase() {
                    Box::new(c.to_uppercase())
                } else if c.is_uppercase() {
                    Box::new(c.to_lowercase())
                } else {
                    Box::new(std::iter::once(c))
                }
            })
            .collect()
    });
}

fn lowercase(editor: &mut Editor) {
    editor.rewrite_selections(str::to_lowercase);
}

fn uppercase(editor: &mut Editor) {
    editor.rewrite_selections(str::to_uppercase);
}

fn move_lines_down(editor: &mut Editor) {
    editor.move_lines(true);
}

fn move_lines_up(editor: &mut Editor) {
    editor.move_lines(false);
}

fn shell_pipe(editor: &mut Editor) {
    editor.shell_prompt(ShellMode::Pipe);
}

fn shell_insert_output(editor: &mut Editor) {
    editor.shell_prompt(ShellMode::Insert);
}

fn shell_append_output(editor: &mut Editor) {
    editor.shell_prompt(ShellMode::Append);
}

fn indent(editor: &mut Editor) {
    editor.shift_lines(true);
}

fn dedent(editor: &mut Editor) {
    editor.shift_lines(false);
}

fn paste_after(editor: &mut Editor) {
    paste(editor, true);
}

fn paste_before(editor: &mut Editor) {
    paste(editor, false);
}

fn paste(editor: &mut Editor, after: bool) {
    let reg = match editor.active_register {
        Some(r) => editor.registers.get(&r).cloned().unwrap_or_default(),
        None => editor.register.clone(),
    };
    if reg.is_empty() {
        return;
    }
    let linewise = reg.ends_with('\n');

    // Pasting over a visible selection replaces exactly what is highlighted.
    // Both p and P use the selection start: "after" and "before" only have a
    // meaning when there is a single cursor.
    if editor.doc().anchor != editor.doc().cursor {
        let (from, to) = selection_range(editor.doc());
        let cursor_to = if linewise {
            from
        } else {
            from + last_grapheme_start(&reg)
        };
        let tx = Transaction::change(&editor.doc().text, std::iter::once((from, to, Some(reg))));
        editor.extend = false;
        let doc = editor.doc_mut();
        doc.apply(tx, cursor_to);
        doc.clamp_cursor(false);
        doc.goal_col = None;
        return;
    }

    let doc = editor.doc_mut();
    let line = doc.cursor_line();

    let (at, text, cursor_to) = if linewise {
        if after {
            let line_chars = doc.line(line).len_chars(); // includes the newline, if present
            let at = doc.line_start(line) + line_chars;
            if line_chars > doc.line_len(line) {
                (at, reg, at)
            } else {
                // Last line without a trailing newline: the break goes in
                // front of the pasted text instead of behind it.
                let text = format!("\n{}", reg.strip_suffix('\n').unwrap());
                (at, text, at + 1)
            }
        } else {
            let at = doc.line_start(line);
            (at, reg, at)
        }
    } else {
        let at = if after {
            position::next_grapheme_boundary(doc.text.slice(..), doc.cursor).min(doc.line_end(line))
        } else {
            doc.cursor
        };
        let cursor_to = at + last_grapheme_start(&reg);
        (at, reg, cursor_to)
    };

    let tx = Transaction::insert(&doc.text, at, text);
    doc.apply(tx, cursor_to);
    doc.clamp_cursor(false);
    doc.goal_col = None;
}

/// Character offset of the start of the final user-perceived character.
fn last_grapheme_start(text: &str) -> usize {
    text.grapheme_indices(true)
        .next_back()
        .map(|(byte, _)| text[..byte].chars().count())
        .unwrap_or(0)
}

/// The class of the char at `pos` — with `big`, punctuation counts as word,
/// so only whitespace separates.
fn class_at(doc: &Document, pos: usize, big: bool) -> CharClass {
    match position::classify(doc.text.char(pos)) {
        CharClass::Punctuation if big => CharClass::Word,
        class => class,
    }
}

fn next_word_start(doc: &Document, mut pos: usize, big: bool) -> usize {
    let len = doc.text.len_chars();
    if pos >= len {
        return len;
    }
    let class = class_at(doc, pos, big);
    if class != CharClass::Whitespace {
        while pos < len && class_at(doc, pos, big) == class {
            pos += 1;
        }
    }
    while pos < len && class_at(doc, pos, big) == CharClass::Whitespace {
        pos += 1;
    }
    pos
}

fn prev_word_start(doc: &Document, mut pos: usize, big: bool) -> usize {
    if pos == 0 {
        return 0;
    }
    pos -= 1;
    while pos > 0 && class_at(doc, pos, big) == CharClass::Whitespace {
        pos -= 1;
    }
    let class = class_at(doc, pos, big);
    if class == CharClass::Whitespace {
        return pos;
    }
    while pos > 0 && class_at(doc, pos - 1, big) == class {
        pos -= 1;
    }
    pos
}

fn word_end(doc: &Document, mut pos: usize, big: bool) -> usize {
    let len = doc.text.len_chars();
    if len == 0 {
        return 0;
    }
    if pos + 1 >= len {
        return len - 1;
    }
    pos += 1;
    while pos < len && class_at(doc, pos, big) == CharClass::Whitespace {
        pos += 1;
    }
    if pos >= len {
        return len - 1;
    }
    let class = class_at(doc, pos, big);
    while pos + 1 < len && class_at(doc, pos + 1, big) == class {
        pos += 1;
    }
    pos
}

fn goto_file_start(editor: &mut Editor) {
    goto_line(editor, 0);
}

fn goto_file_end(editor: &mut Editor) {
    let last = editor.doc().line_count().saturating_sub(1);
    goto_line(editor, last);
}

/// `gg`/`G` go to their end of the file — unless a count names a line, so
/// `42gg` and `42G` both jump to line 42.
fn goto_line(editor: &mut Editor, default: usize) {
    let line = editor
        .count
        .take()
        .map(|n| n.saturating_sub(1))
        .unwrap_or(default);
    editor.push_jump();
    let doc = editor.doc_mut();
    doc.cursor = doc.line_start(line.min(doc.line_count().saturating_sub(1)));
    doc.goal_col = None;
}

fn scroll_by(editor: &mut Editor, lines: isize) {
    let past_end = editor.mode == Mode::Insert;
    move_vertical(editor.doc_mut(), lines, past_end);
}

fn half_page_down(editor: &mut Editor) {
    let n = (editor.text_height() / 2).max(1) as isize;
    scroll_by(editor, n);
}

fn half_page_up(editor: &mut Editor) {
    let n = (editor.text_height() / 2).max(1) as isize;
    scroll_by(editor, -n);
}

fn page_down(editor: &mut Editor) {
    let n = editor.text_height().max(1) as isize;
    scroll_by(editor, n);
}

fn page_up(editor: &mut Editor) {
    let n = editor.text_height().max(1) as isize;
    scroll_by(editor, -n);
}

// ---- mode changes ----------------------------------------------------------

/// `i` types before the selection, `a` after it; with nothing selected,
/// before or after the character under the caret.
fn insert_mode(editor: &mut Editor) {
    editor.map_selections(|_, (a, c)| (a.min(c), a.min(c)));
    editor.set_mode(Mode::Insert);
}

fn insert_at_line_start(editor: &mut Editor) {
    move_line_first_nonblank(editor);
    editor.set_mode(Mode::Insert);
}

fn append(editor: &mut Editor) {
    editor.set_mode(Mode::Insert);
    let doc = editor.doc_mut();
    let line = doc.cursor_line();
    if doc.anchor != doc.cursor {
        doc.cursor = doc.anchor.max(doc.cursor);
    } else if doc.line_len(line) > 0 {
        doc.cursor += 1;
    }
    doc.clamp_cursor(true);
}

fn append_at_line_end(editor: &mut Editor) {
    editor.set_mode(Mode::Insert);
    let doc = editor.doc_mut();
    let line = doc.cursor_line();
    doc.cursor = doc.line_end(line);
}

/// Leading whitespace of a line, copied so new lines keep the indent.
pub(crate) fn indent_of(doc: &Document, line: usize) -> String {
    let slice = doc.line(line);
    let len = doc.line_len(line);
    let mut out = String::new();
    for i in 0..len {
        let c = slice.char(i);
        if c == ' ' || c == '\t' {
            out.push(c);
        } else {
            break;
        }
    }
    out
}

fn open_below(editor: &mut Editor) {
    editor.set_mode(Mode::Insert);
    let doc = editor.doc_mut();
    let line = doc.cursor_line();
    let indent = indent_of(doc, line);
    let at = doc.line_end(line);
    let text = format!("\n{indent}");
    let tx = Transaction::insert(&doc.text, at, text.clone());
    doc.apply(tx, at + text.chars().count());
}

fn open_above(editor: &mut Editor) {
    editor.set_mode(Mode::Insert);
    let doc = editor.doc_mut();
    let line = doc.cursor_line();
    let indent = indent_of(doc, line);
    let at = doc.line_start(line);
    let text = format!("{indent}\n");
    let tx = Transaction::insert(&doc.text, at, text);
    doc.apply(tx, at + indent.chars().count());
}

fn normal_mode(editor: &mut Editor) {
    // Esc while already in normal mode dismisses the extra cursors; Esc out of
    // insert keeps them, so the result of a multi-cursor edit stays visible.
    if editor.mode == Mode::Normal {
        editor.doc_mut().extra.clear();
    }
    if editor.mode == Mode::Normal {
        editor.collapse_to_heads();
    }
    editor.extend = false;
    editor.set_mode(Mode::Normal);
}

fn command_mode(editor: &mut Editor) {
    editor.command_line.clear();
    editor.set_mode(Mode::Command);
}

// ---- edits -----------------------------------------------------------------

fn delete_char(editor: &mut Editor) {
    let count = editor.take_count();
    let doc = editor.doc_mut();
    let line = doc.cursor_line();
    let end = doc.line_end(line);
    let to = (doc.cursor + count).min(end);
    doc.delete_range(doc.cursor, to);
    doc.clamp_cursor(false);
}

fn delete_line(editor: &mut Editor) {
    let count = editor.take_count();
    let (from, to) = {
        let doc = editor.doc();
        let line = doc.cursor_line();
        let last = doc.line_count().saturating_sub(1);
        let end_line = (line + count - 1).min(last);

        let from = doc.line_start(line);
        let to = if end_line < last {
            doc.line_start(end_line + 1)
        } else {
            // Last line: take the preceding newline instead so no blank line
            // is left.
            doc.text.len_chars()
        };
        let from = if end_line == last && line > 0 {
            doc.line_end(line - 1)
        } else {
            from
        };
        (from, to)
    };
    if from >= to {
        return;
    }
    // Into the register, so `dd p` moves a line like vim.
    let text = editor.doc().text.slice(from..to).to_string();
    push_register(editor, &text);
    let doc = editor.doc_mut();
    doc.delete_range(from, to);
    doc.clamp_cursor(false);
    doc.goal_col = None;
}

fn delete_to_line_end(editor: &mut Editor) {
    let doc = editor.doc_mut();
    let line = doc.cursor_line();
    let end = doc.line_end(line);
    doc.delete_range(doc.cursor, end);
    doc.clamp_cursor(false);
}

fn join_lines(editor: &mut Editor) {
    let doc = editor.doc_mut();
    let line = doc.cursor_line();
    if line + 1 >= doc.line_count() {
        return;
    }

    let end = doc.line_end(line);
    let next_start = doc.line_start(line + 1);
    let next_len = doc.line_len(line + 1);
    let next_slice = doc.line(line + 1);

    let mut skip = 0;
    while skip < next_len && next_slice.char(skip).is_whitespace() {
        skip += 1;
    }

    let separator = if next_len == skip { "" } else { " " };
    let tx = Transaction::change(
        &doc.text,
        [(end, next_start + skip, Some(separator.to_string()))],
    );
    doc.apply(tx, end);
    doc.clamp_cursor(false);
}

/// Pipe the buffer through the extension's formatter (config `[fmt]` or the
/// built-in table) and replace it with the output. `None` means no file or no
/// formatter for it; `Some(Err)` carries the failure, buffer untouched.
///
/// ponytail: blocks the editor for the formatter's runtime; they're fast.
fn run_formatter(editor: &mut Editor) -> Option<Result<&'static str, String>> {
    use std::io::Write as _;
    use std::process::{Command as Proc, Stdio};

    let path = editor.doc().path.clone()?;
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let command = crate::config::formatter(ext)?;
    // A `{file}` command was handed the path, so it may rewrite the file itself
    // (`rustfmt {file}`) instead of filtering stdin. That is still our write:
    // re-stamp below so the save guard does not read it as an external edit.
    // But only when disk matched us beforehand. Otherwise the re-stamp would
    // also bless an external change (a checkout) and the save would clobber it.
    let in_place = command.contains("{file}") && editor.doc().disk_in_sync();
    // `{tmp}`: a formatter that rewrites the file it is given rather than
    // filtering stdin (`oxigen fmt`) gets a copy of the *buffer* — on :w the
    // real file is still the unformatted version, and may not exist yet.
    let tmp = command
        .contains("{tmp}")
        .then(|| std::env::temp_dir().join(format!("crow-fmt-{}.{ext}", std::process::id())));
    let src = editor.doc().text.to_string();
    if let Some(tmp) = &tmp {
        if let Err(e) = std::fs::write(tmp, &src) {
            return Some(Err(format!("{}: {e}", tmp.display())));
        }
    }
    // Split the template, then fill in each word, so a path with a space in
    // it stays one argument.
    let file = path.to_string_lossy();
    let tmp_or_file = tmp.as_deref().unwrap_or(&path).to_string_lossy();
    let mut words = command
        .split_whitespace()
        .map(|w| w.replace("{file}", &file).replace("{tmp}", &tmp_or_file));
    let program = words.next().unwrap_or_default();
    let program = program.as_str();

    let spawned = Proc::new(program)
        .args(words)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            if let Some(tmp) = &tmp {
                let _ = std::fs::remove_file(tmp);
            }
            if e.kind() == std::io::ErrorKind::NotFound {
                if editor.offer_install(program) {
                    return None; // the status line is now the install prompt
                }
                return Some(Err(format!("{program}: not installed")));
            }
            return Some(Err(format!("{program}: {e}")));
        }
    };
    // Feed stdin from its own thread: a formatter that streams fills its
    // stdout pipe and stops reading, and writing all of stdin first would
    // then wait on it forever while it waits on us.
    let mut stdin = child.stdin.take().unwrap();
    let input = src.clone();
    let feeder = std::thread::spawn(move || {
        let _ = stdin.write_all(input.as_bytes());
    });
    let out = child.wait_with_output();
    let _ = feeder.join();
    let out = match out {
        Ok(o) => o,
        Err(e) => {
            if let Some(tmp) = &tmp {
                let _ = std::fs::remove_file(tmp);
            }
            return Some(Err(format!("{program}: {e}")));
        }
    };
    // Read the copy back before the status check: a formatter that exits
    // non-zero still leaves its temp file behind.
    let rewritten = tmp.map(|tmp| {
        let text = std::fs::read_to_string(&tmp).unwrap_or_default();
        let _ = std::fs::remove_file(&tmp);
        text
    });
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let first = err
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("failed");
        return Some(Err(format!("{program}: {first}")));
    }

    if in_place {
        editor.doc_mut().restamp();
    }
    // The buffer holds `\n` only (`Document::crlf` restores `\r\n` on save),
    // and a formatter that kept the file's own endings must not undo that.
    let new = rewritten
        .unwrap_or_else(|| String::from_utf8_lossy(&out.stdout).into_owned())
        .replace("\r\n", "\n");
    if new.is_empty() || new == src {
        return Some(Ok("already formatted"));
    }
    let new_len = new.chars().count();
    let doc = editor.doc_mut();
    let cursor = doc.cursor;
    let tx = Transaction::change(&doc.text, [(0, doc.text.len_chars(), Some(new))]);
    doc.apply(tx, cursor.min(new_len));
    doc.anchor = doc.cursor;
    doc.extra.clear();
    doc.clamp_cursor(false);
    Some(Ok("formatted"))
}

fn format_buffer(editor: &mut Editor) {
    match run_formatter(editor) {
        Some(Ok(what)) => editor.set_status(what),
        Some(Err(e)) => editor.set_status(e),
        // An armed install offer already owns the status line.
        None if editor.pending_install.is_some() => {}
        // No formatter crow knows of — but the language server may be one.
        None if editor.lsp_format() => editor.set_status("formatting…"),
        None => editor.set_status("no formatter for this buffer (see [fmt] in crow.toml)"),
    }
}

/// Rewrite the version on the cursor line of a package manifest to the
/// latest its registry reported (the ↑ badge).
fn dep_upgrade(editor: &mut Editor) {
    let kind = editor
        .doc()
        .path
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .and_then(crate::deps::manifest_kind);
    let Some(kind) = kind else {
        editor.set_status("not a package manifest");
        return;
    };
    let line_idx = editor.doc().cursor_line();
    let line: String = editor.doc().line(line_idx).chars().collect();
    let Some(name) = crate::deps::line_dep(kind, &line) else {
        editor.set_status("no dependency on this line");
        return;
    };
    let latest = editor
        .dep_info
        .get(&(kind, name.clone()))
        .and_then(|(_, latest)| latest.clone());
    let Some(latest) = latest else {
        editor.set_status(format!("no version info for {name} (still fetching?)"));
        return;
    };
    let Some((from, to)) = crate::deps::version_span(kind, &line) else {
        editor.set_status("no version number on this line to rewrite");
        return;
    };
    let old: String = line.chars().skip(from).take(to - from).collect();
    if old == latest {
        editor.set_status(format!("{name} is already {latest}"));
        return;
    }
    let doc = editor.doc_mut();
    let start = doc.line_start(line_idx);
    let tx = Transaction::change(
        &doc.text,
        [(start + from, start + to, Some(latest.clone()))],
    );
    let cursor = doc.cursor;
    doc.apply(tx, cursor);
    doc.clamp_cursor(false);
    editor.set_status(format!("{name}: {old} → {latest} (reinstall to apply)"));
}

fn undo(editor: &mut Editor) {
    if !editor.doc_mut().undo() {
        editor.set_status("Already at oldest change");
    }
    editor.doc_mut().clamp_cursor(false);
}

fn redo(editor: &mut Editor) {
    if !editor.doc_mut().redo() {
        editor.set_status("Already at newest change");
    }
    editor.doc_mut().clamp_cursor(false);
}

// ---- insert mode -----------------------------------------------------------

/// One level of indentation: what `.editorconfig` says, else the style
/// already on the line — tabs if its indent has tabs, else `tab_width`
/// spaces.
pub fn indent_unit(doc: &Document, indent: &str) -> String {
    let tabs = doc
        .editorconfig
        .indent_tabs
        .unwrap_or_else(|| indent.contains('\t'));
    if tabs {
        "\t".to_string()
    } else {
        " ".repeat(tab_width())
    }
}

fn insert_newline(editor: &mut Editor) {
    let doc = editor.doc_mut();
    let line = doc.cursor_line();
    let indent = indent_of(doc, line);
    // Don't carry indentation past the cursor if the cursor is inside it.
    let (_, col) = doc.cursor_line_col();
    let indent: String = indent.chars().take(col).collect();

    let prev = (doc.cursor > 0).then(|| doc.text.char(doc.cursor - 1));
    let next = (doc.cursor < doc.text.len_chars()).then(|| doc.text.char(doc.cursor));
    let opener = matches!(prev, Some('{') | Some('(') | Some('['));
    let closes = matches!(
        (prev, next),
        (Some('{'), Some('}')) | (Some('('), Some(')')) | (Some('['), Some(']'))
    );

    // ponytail: brace-aware indent only for the primary cursor; with extra
    // cursors every cursor gets the plain newline+indent.
    if opener && doc.extra.is_empty() {
        let unit = indent_unit(doc, &indent);
        if closes {
            // `{|}` + Enter -> the closer moves to its own line and the
            // cursor lands on the indented one between.
            let at = doc.cursor;
            let text = format!("\n{indent}{unit}\n{indent}");
            let tx = Transaction::insert(&doc.text, at, text);
            doc.apply(tx, at + 1 + indent.chars().count() + unit.chars().count());
        } else {
            doc.insert_at_cursor(&format!("\n{indent}{unit}"));
        }
    } else {
        doc.insert_at_cursor(&format!("\n{indent}"));
    }
}

fn buffers(editor: &mut Editor) {
    editor.buffer_picker();
}

fn show_change(editor: &mut Editor) {
    let doc = editor.doc();
    let line = doc.cursor_line();
    let text = |l: usize| doc.line(l).chars().take(doc.line_len(l)).collect();
    match doc.vcs.diff_at(line, text) {
        Some(lines) => editor.open_hover(&lines.join("\n")),
        None => editor.set_status("no change here since the last seal"),
    }
}

fn increment(editor: &mut Editor) {
    add_to_number(editor, 1);
}

fn decrement(editor: &mut Editor) {
    add_to_number(editor, -1);
}

/// vim's `C-a`: the number (or `YYYY-MM-DD` date) under the cursor, or the
/// first after it on the line, goes up by `sign` × the count. The cursor
/// ends on its last character.
fn add_to_number(editor: &mut Editor, sign: i64) {
    let by = editor.take_count() as i64 * sign;
    let doc = editor.doc_mut();
    let line = doc.cursor_line();
    let start = doc.line_start(line);
    let text: String = doc.line(line).chars().take(doc.line_len(line)).collect();
    let Some((from, to, new)) = bump_number(&text, doc.cursor - start, by) else {
        return;
    };
    let end = start + from + new.chars().count() - 1;
    let tx = Transaction::change(&doc.text, [(start + from, start + to, Some(new))]);
    doc.apply(tx, end);
}

/// The edit `C-a` makes to `line` with the cursor at char `col`: (from, to,
/// replacement) in chars. Decimal (leading zeros kept), `0x` hex (width and
/// case kept), or an ISO date, whose part under the cursor moves — the day
/// when the cursor is before it.
fn bump_number(line: &str, col: usize, by: i64) -> Option<(usize, usize, String)> {
    let re = regex::Regex::new(r"(\d{4})-(\d{2})-(\d{2})|0[xX][0-9a-fA-F]+|-?\d+").ok()?;
    let col_byte = line.char_indices().nth(col).map_or(line.len(), |(b, _)| b);
    let caps = re
        .captures_iter(line)
        .find(|c| c.get(0).unwrap().end() > col_byte)?;
    let m = caps.get(0)?;
    let chars = |b: usize| line[..b].chars().count();
    let s = m.as_str();
    let new = if let (Some(y), Some(mo), Some(d)) = (caps.get(1), caps.get(2), caps.get(3)) {
        let (mut year, mut month, mut day): (i64, i64, i64) = (
            y.as_str().parse().ok()?,
            mo.as_str().parse().ok()?,
            d.as_str().parse().ok()?,
        );
        if col_byte >= y.start() && col_byte < y.end() {
            year += by;
        } else if col_byte >= mo.start() && col_byte < mo.end() {
            let months = year * 12 + month - 1 + by;
            (year, month) = (months.div_euclid(12), months.rem_euclid(12) + 1);
        } else {
            let days = days_from_civil(year, month, 1) + day - 1 + by;
            (year, month, day) = civil_from_days(days);
        }
        let last = civil_from_days(days_from_civil(year + month / 12, month % 12 + 1, 1) - 1).2;
        format!("{year:04}-{month:02}-{:02}", day.min(last))
    } else if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        let n = i128::from_str_radix(hex, 16).ok()? + i128::from(by);
        let width = hex.len();
        let digits = if hex.chars().any(|c| c.is_ascii_uppercase()) {
            format!("{:0width$X}", n.max(0))
        } else {
            format!("{:0width$x}", n.max(0))
        };
        format!("{}{digits}", &s[..2])
    } else {
        let n = s.parse::<i128>().ok()? + i128::from(by);
        let digits = s.trim_start_matches('-');
        if digits.len() > 1 && digits.starts_with('0') {
            let width = digits.len();
            format!("{}{:0width$}", if n < 0 { "-" } else { "" }, n.abs())
        } else {
            n.to_string()
        }
    };
    Some((chars(m.start()), chars(m.end()), new))
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's
/// algorithm), and back.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn toggle_fold(editor: &mut Editor) {
    let doc = editor.doc_mut();
    let line = doc.cursor_line();
    if doc.open_folds_headed(line) {
        return;
    }
    doc.settle_syntax(); // the fold comes off the tree when there is one
    let Some((head, last)) = fold_range(doc, line) else {
        editor.set_status("nothing to fold here");
        return;
    };
    let (h, e) = (doc.line_start(head), doc.line_start(last));
    doc.folds.push((h, e));
    if line != head {
        doc.cursor = h;
        doc.goal_col = None;
    }
}

fn unfold_all(editor: &mut Editor) {
    editor.doc_mut().folds.clear();
}

/// The lines (header, last) of the block a fold at `line` should close: the
/// innermost multi-line syntax node around the line when there is a tree,
/// else the run of deeper-indented lines under it (or under the line above
/// it with less indent).
fn fold_range(doc: &Document, line: usize) -> Option<(usize, usize)> {
    if let Some(tree) = doc.syntax.as_ref().and_then(|s| s.tree.as_ref()) {
        let col = (0..doc.line_len(line))
            .find(|&i| !doc.line(line).char(i).is_whitespace())
            .unwrap_or(0);
        let byte = doc.text.char_to_byte(doc.line_start(line) + col);
        let mut node = tree.root_node().descendant_for_byte_range(byte, byte)?;
        loop {
            let start = node.start_position().row;
            let end = node.end_position();
            // A node that runs to the start of the next line ends on this one.
            let last = if end.column == 0 {
                end.row.saturating_sub(1)
            } else {
                end.row
            };
            if last > start && node.parent().is_some() {
                return Some((start, last.min(doc.line_count().saturating_sub(1))));
            }
            node = node.parent()?;
        }
    }
    let indent = |l: usize| {
        let s = doc.line(l);
        let len = doc.line_len(l);
        (0..len).position(|i| !s.char(i).is_whitespace())
    };
    let count = doc.line_count();
    let next_text = (line + 1..count).find(|&l| indent(l).is_some());
    let mut head = line;
    let deeper_below =
        matches!((indent(line), next_text.and_then(indent)), (Some(a), Some(b)) if b > a);
    if !deeper_below {
        let here = indent(line)?;
        head = (0..line)
            .rev()
            .find(|&l| indent(l).is_some_and(|i| i < here))?;
    }
    let base = indent(head)?;
    let mut last = head;
    for l in head + 1..count {
        match indent(l) {
            Some(i) if i <= base => break,
            Some(_) => last = l,
            None => {} // blank lines belong to the block only if text follows
        }
    }
    (last > head).then_some((head, last))
}

fn insert_tab(editor: &mut Editor) {
    // Inside an expanded snippet, Tab walks its stops instead.
    if editor.doc_mut().next_snippet_stop() {
        editor.keep_selection = true;
        return;
    }
    let doc = editor.doc_mut();
    let indent = indent_of(doc, doc.cursor_line());
    let unit = indent_unit(doc, &indent);
    doc.insert_at_cursor(&unit);
}

fn delete_backward(editor: &mut Editor) {
    let doc = editor.doc_mut();
    if doc.placeholder && doc.anchor != doc.cursor {
        doc.take_placeholder();
        return;
    }
    if doc.cursor == 0 {
        return;
    }
    let from = position::prev_grapheme_boundary(doc.text.slice(..), doc.cursor);
    // Backspacing an opener eats its auto-closed partner too.
    let prev = doc.text.char(doc.cursor - 1);
    let next = (doc.cursor < doc.text.len_chars()).then(|| doc.text.char(doc.cursor));
    let empty_pair = matches!(
        (prev, next),
        ('(', Some(')'))
            | ('[', Some(']'))
            | ('{', Some('}'))
            | ('"', Some('"'))
            | ('\'', Some('\''))
    );
    let to = if empty_pair && crate::config::autoclose() {
        doc.cursor + 1
    } else {
        doc.cursor
    };
    doc.delete_range(from, to);
}

/// `C-w` in insert mode: back over whitespace, then one word — never past
/// the line start, where it joins the line to the one above instead.
fn delete_word_backward(editor: &mut Editor) {
    let doc = editor.doc_mut();
    if doc.placeholder && doc.anchor != doc.cursor {
        doc.take_placeholder();
        return;
    }
    if doc.cursor == 0 {
        return;
    }
    let line_start = doc.line_start(doc.text.char_to_line(doc.cursor));
    let from = if doc.cursor == line_start {
        doc.cursor - 1
    } else {
        prev_word_start(doc, doc.cursor, false).max(line_start)
    };
    doc.delete_range(from, doc.cursor);
}

/// `C-u` in insert mode: back to where the indent ends, so what was typed on
/// the line goes and the indent stays; from inside the indent, to the line
/// start; at the line start, join the line to the one above.
fn delete_to_line_start(editor: &mut Editor) {
    let doc = editor.doc_mut();
    if doc.cursor == 0 {
        return;
    }
    let line = doc.text.char_to_line(doc.cursor);
    let start = doc.line_start(line);
    let text = doc.line(line);
    let indent = (0..doc.line_len(line))
        .take_while(|&i| matches!(text.char(i), ' ' | '\t'))
        .count();
    let from = if doc.cursor > start + indent {
        start + indent
    } else if doc.cursor > start {
        start
    } else {
        doc.cursor - 1
    };
    doc.delete_range(from, doc.cursor);
}

fn insert_register(editor: &mut Editor) {
    await_char(editor, CharWait::InsertRegister, "insert register…");
}

fn delete_forward(editor: &mut Editor) {
    let doc = editor.doc_mut();
    if doc.cursor >= doc.text.len_chars() {
        return;
    }
    let to = position::next_grapheme_boundary(doc.text.slice(..), doc.cursor);
    doc.delete_range(doc.cursor, to);
}

// ---- buffers and lifecycle -------------------------------------------------

fn next_buffer(editor: &mut Editor) {
    editor.push_jump();
    editor.current = (editor.current + 1) % editor.documents.len();
}

fn prev_buffer(editor: &mut Editor) {
    editor.push_jump();
    editor.current = (editor.current + editor.documents.len() - 1) % editor.documents.len();
}

fn markdown_preview(editor: &mut Editor) {
    editor.toggle_preview();
}

fn path_to_terminal(editor: &mut Editor) {
    editor.path_to_terminal();
}

fn terminal(editor: &mut Editor) {
    editor.toggle_terminal();
}

fn toggle_wrap(editor: &mut Editor) {
    let on = crate::config::toggle_soft_wrap();
    if !on {
        editor.doc_mut().view_row = 0;
    }
    editor.set_status(if on { "soft wrap on" } else { "soft wrap off" });
}

/// The line-comment token for a buffer, or `None` where the language has no
/// line comment (markdown, HTML) and this command has nothing honest to do.
fn comment_token(doc: &Document) -> Option<&'static str> {
    let ext = doc
        .path
        .as_ref()
        .and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .unwrap_or("");
    Some(match ext {
        "rs" | "js" | "jsx" | "mjs" | "cjs" | "ts" | "mts" | "tsx" | "c" | "h" | "cpp" | "hpp"
        | "cc" | "cxx" | "hh" | "go" | "java" | "cs" | "zig" | "odin" | "php" | "oxi" | "swift"
        | "kt" | "scala" | "dart" => "//",
        "py" | "sh" | "bash" | "zsh" | "yml" | "yaml" | "toml" | "rb" | "pl" | "r" | "nix"
        | "gitignore" | "dockerfile" | "mk" => "#",
        "lua" | "sql" | "hs" | "elm" => "--",
        "vim" => "\"",
        "el" | "lisp" | "clj" => ";",
        _ => return None,
    })
}

/// `gc` — comment the selected lines, or uncomment them when they already are.
///
/// The token goes in at the shallowest indent of the block, so a commented
/// block keeps its shape instead of flattening to column zero.
fn toggle_comment(editor: &mut Editor) {
    let Some(token) = comment_token(editor.doc()) else {
        editor.set_status("no line-comment syntax for this buffer");
        return;
    };
    let doc = editor.doc();
    // Every line any selection touches: one selection's lines, or one line
    // under each of many cursors.
    let last_line = doc.line_count().saturating_sub(1);
    let touched: std::collections::BTreeSet<usize> = editor
        .selections()
        .into_iter()
        .flat_map(|(from, to)| {
            let first = doc.text.char_to_line(from.min(doc.text.len_chars()));
            let last = doc
                .text
                .char_to_line(to.saturating_sub(1).max(from).min(doc.text.len_chars()))
                .min(last_line);
            first..=last
        })
        .collect();

    // (line, indent in chars, already commented)
    let lines: Vec<(usize, usize, bool)> = touched
        .into_iter()
        .filter_map(|l| {
            let text: String = doc.line(l).chars().take(doc.line_len(l)).collect();
            let rest = text.trim_start();
            // In chars, like every offset it is added to: a no-break or
            // ideographic space is one char but two or three bytes.
            let indent = text[..text.len() - rest.len()].chars().count();
            (!rest.is_empty()).then(|| (l, indent, rest.starts_with(token)))
        })
        .collect();
    if lines.is_empty() {
        return;
    }
    let uncomment = lines.iter().all(|&(_, _, c)| c);
    let column = lines.iter().map(|&(_, i, _)| i).min().unwrap_or(0);

    let changes: Vec<(usize, usize, Option<String>)> = lines
        .iter()
        .map(|&(l, indent, _)| {
            let start = doc.line_start(l);
            if uncomment {
                // Eat the token and the single space after it, if there is one.
                let at = start + indent + token.chars().count();
                let space = doc.text.get_char(at) == Some(' ');
                (start + indent, at + usize::from(space), None)
            } else {
                (start + column, start + column, Some(format!("{token} ")))
            }
        })
        .collect();

    let tx = Transaction::change(&doc.text, changes);
    let (cursor, anchor) = (tx.map_pos(doc.cursor, false), tx.map_pos(doc.anchor, false));
    let doc = editor.doc_mut();
    doc.apply(tx, cursor);
    doc.anchor = anchor;
    doc.commit_undo_group();
    editor.keep_selection = true;
}

/// `ms` — arm the surround; the next key says what to wrap with.
fn surround(editor: &mut Editor) {
    editor.awaiting_surround = true;
    // The selection is the whole point of the command, so it has to survive
    // the keypress that only arms it.
    editor.keep_selection = true;
    editor.set_status("surround with: ( [ { < \" ' ` or any character");
}

/// Wrap the selection in `open` and its partner. Called by `handle_key` with
/// the character typed after `ms`.
pub fn surround_with(editor: &mut Editor, open: char) {
    let close = match open {
        '(' | ')' => ')',
        '[' | ']' => ']',
        '{' | '}' => '}',
        '<' | '>' => '>',
        c => c,
    };
    let open = match open {
        ')' => '(',
        ']' => '[',
        '}' => '{',
        '>' => '<',
        c => c,
    };
    let doc = editor.doc();
    let (from, to) = selection_range(doc);
    let tx = Transaction::change(
        &doc.text,
        [
            (from, from, Some(open.to_string())),
            (to, to, Some(close.to_string())),
        ],
    );
    let doc = editor.doc_mut();
    doc.apply(tx, from + 1);
    doc.anchor = from;
    doc.cursor = to + 1;
    doc.commit_undo_group();
    editor.keep_selection = true;
    editor.set_status(format!("surrounded with {open}{close}"));
}

/// Cut whitespace hanging off the end of every line.
///
/// Never in markdown: two trailing spaces there are a hard line break, and
/// silently deleting them rewrites the document.
fn strip_trailing_whitespace(editor: &mut Editor) {
    let own = editor.doc().editorconfig.trim_trailing_whitespace;
    if own == Some(false) || (own.is_none() && !crate::config::strip_trailing_whitespace()) {
        return;
    }
    let ext = editor
        .doc()
        .path
        .as_ref()
        .and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_string();
    if own.is_none() && matches!(ext.as_str(), "md" | "markdown") {
        return;
    }
    let doc = editor.doc();
    let mut changes = Vec::new();
    for line in 0..doc.line_count() {
        let start = doc.line_start(line);
        let len = doc.line_len(line);
        let slice = doc.line(line);
        let mut at = len;
        while at > 0 && matches!(slice.char(at - 1), ' ' | '\t') {
            at -= 1;
        }
        if at < len {
            changes.push((start + at, start + len, None));
        }
    }
    if changes.is_empty() {
        return;
    }
    let tx = Transaction::change(&doc.text, changes);
    let cursor = tx.map_pos(doc.cursor, false);
    let doc = editor.doc_mut();
    doc.apply(tx, cursor);
    doc.clamp_cursor(false);
    doc.commit_undo_group();
}

/// `insert_final_newline = true` in `.editorconfig`: a file that doesn't
/// end in a newline gets one on write, as its own undo step.
fn add_final_newline(editor: &mut Editor) {
    let doc = editor.doc_mut();
    let len = doc.text.len_chars();
    if doc.editorconfig.insert_final_newline != Some(true)
        || len == 0
        || doc.text.char(len - 1) == '\n'
    {
        return;
    }
    let tx = Transaction::insert(&doc.text, len, "\n");
    let cursor = doc.cursor;
    doc.apply(tx, cursor);
    doc.commit_undo_group();
}

fn split_vertical(editor: &mut Editor) {
    editor.split_window(true);
}

fn split_horizontal(editor: &mut Editor) {
    editor.split_window(false);
}

fn next_window(editor: &mut Editor) {
    editor.focus_next_window();
}

fn save(editor: &mut Editor) {
    save_with(editor, false);
}

/// `force` waives the external-modification guard — that is `:w!`, which cannot
/// be a registry entry because command names have to be Rust idents.
pub fn save_with(editor: &mut Editor, force: bool) {
    if editor.doc().refactor.is_some() {
        editor.write_refactor();
        return;
    }
    strip_trailing_whitespace(editor);
    add_final_newline(editor);
    // Format first; a broken formatter never blocks the write.
    let fmt_err = match crate::config::format_on_save().then(|| run_formatter(editor)) {
        Some(Some(Err(e))) => Some(e),
        // A missing formatter armed the install offer: carry its prompt into
        // the "written" message so the (y/N) stays visible.
        Some(None) if editor.pending_install.is_some() => Some(editor.status.clone()),
        _ => None,
    };
    match editor.doc_mut().save(force) {
        Ok(()) => {
            editor.lsp_did_save();
            // A file saved for the first time may now be one ivaldi knows.
            if editor.doc().vcs.base == crate::vcs::Base::NoRepo {
                editor.request_vcs(editor.current);
            }
            let name = editor.doc().name();
            let lines = editor.doc().line_count();
            match fmt_err {
                Some(e) => editor.set_status(format!("\"{name}\" {lines}L written ({e})")),
                None => editor.set_status(format!("\"{name}\" {lines}L written")),
            }
        }
        Err(e) => editor.set_status(format!("Error: {e}")),
    }
}

fn quit(editor: &mut Editor) {
    // Closing a window never loses data — the buffer stays open — so only the
    // last window checks for unsaved changes.
    if editor.window_count() > 1 {
        editor.close_focused_window();
        return;
    }
    quit_if_all_saved(editor);
}

/// Quit, unless some buffer (any of them, not just this one: quitting closes
/// them all) has changes that were never written.
pub(crate) fn quit_if_all_saved(editor: &mut Editor) {
    if let Some(doc) = editor.documents.iter().find(|d| d.modified) {
        let msg = format!(
            "{} has unsaved changes — :wa to write all, :q! to discard",
            doc.name()
        );
        editor.set_status(msg);
        return;
    }
    editor.should_quit = true;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bump_number_handles_decimal_hex_and_dates() {
        let b = bump_number;
        assert_eq!(
            b("x = 9;", 0, 1),
            Some((4, 5, "10".into())),
            "first number after the cursor"
        );
        assert_eq!(b("a -3", 3, 5), Some((2, 4, "2".into())));
        assert_eq!(
            b("007", 0, 1),
            Some((0, 3, "008".into())),
            "leading zeros keep the width"
        );
        assert_eq!(b("0xFF", 1, 1), Some((0, 4, "0x100".into())));
        assert_eq!(b("0x0f", 0, -1), Some((0, 4, "0x0e".into())));
        assert_eq!(
            b("2024-02-28", 9, 2),
            Some((0, 10, "2024-03-01".into())),
            "day rolls over"
        );
        assert_eq!(
            b("2024-01-31", 5, 1),
            Some((0, 10, "2024-02-29".into())),
            "month clamps the day"
        );
        assert_eq!(b("2024-12-05", 0, 1), Some((0, 10, "2025-12-05".into())));
        assert_eq!(b("2024-12-05", 6, 1), Some((0, 10, "2025-01-05".into())));
        assert_eq!(b("no digits", 0, 1), None);
        assert_eq!(
            b("1 2", 2, 1),
            Some((2, 3, "3".into())),
            "past the first: the one under the cursor"
        );
    }

    #[test]
    fn ctrl_a_adds_the_count_at_every_cursor() {
        let mut editor = crate::editor::tests::editor_with(
            "v1
v9
",
        );
        crate::editor::tests::press(&mut editor, "C C-a");
        assert_eq!(
            editor.doc().text.to_string(),
            "v2
v10
"
        );
        crate::editor::tests::press(&mut editor, ", 5 C-x");
        assert_eq!(
            editor.doc().text.to_string(),
            "v-3
v10
"
        );
    }
    use crate::editor::tests::{editor_with, press};

    /// A buffer that knows what language it is, so `gc` and the save-time
    /// whitespace strip can tell a `//` file from a `#` one.
    fn editor_named(text: &str, name: &str) -> Editor {
        let mut editor = editor_with(text);
        editor.doc_mut().path = Some(std::path::PathBuf::from(name));
        editor
    }

    #[test]
    fn gc_comments_every_line_of_a_cv_block() {
        let mut editor = editor_named("let a = 1;\nlet b = 2;\nlet c = 3;\n", "x.rs");
        press(&mut editor, "C-v j j");
        press(&mut editor, "gc");
        assert_eq!(
            editor.doc().text.to_string(),
            "// let a = 1;\n// let b = 2;\n// let c = 3;\n"
        );
    }

    #[test]
    fn gc_comments_a_block_and_takes_it_back_off() {
        let mut editor = editor_named("fn a() {\n    let x = 1;\n}\n", "x.rs");
        // Select the middle line and comment it.
        press(&mut editor, "j");
        press(&mut editor, "gc");
        assert_eq!(
            editor.doc().text.to_string(),
            "fn a() {\n    // let x = 1;\n}\n"
        );
        press(&mut editor, "gc");
        assert_eq!(
            editor.doc().text.to_string(),
            "fn a() {\n    let x = 1;\n}\n"
        );
    }

    /// The token goes in at the block's shallowest indent, and a block that is
    /// only partly commented gets commented rather than half-uncommented.
    #[test]
    fn gc_keeps_the_blocks_shape() {
        let mut editor = editor_named("a\n    b\n\n  c\n", "x.py");
        press(&mut editor, "V");
        for _ in 0..3 {
            press(&mut editor, "V");
        }
        press(&mut editor, "gc");
        assert_eq!(editor.doc().text.to_string(), "# a\n#     b\n\n#   c\n");
    }

    /// Indent that isn't ASCII (a no-break space, an ideographic space) is
    /// more bytes than chars; the token still goes in, and comes out, right
    /// after it, including on a last line with nothing after it to absorb an
    /// offset that runs long.
    #[test]
    fn gc_measures_unicode_indent_in_chars() {
        let mut editor = editor_named("\u{3000}x", "x.py");
        press(&mut editor, "gc");
        assert_eq!(editor.doc().text.to_string(), "\u{3000}# x");
        press(&mut editor, "gc");
        assert_eq!(editor.doc().text.to_string(), "\u{3000}x");

        let mut editor = editor_named("\u{a0}# x\n", "x.py");
        press(&mut editor, "gc");
        assert_eq!(editor.doc().text.to_string(), "\u{a0}x\n");
    }

    #[test]
    fn gc_says_so_when_the_language_has_no_line_comment() {
        let mut editor = editor_named("hello\n", "notes.md");
        press(&mut editor, "gc");
        assert_eq!(editor.doc().text.to_string(), "hello\n");
        assert!(editor.status.contains("no line-comment"));
    }

    #[test]
    fn ms_wraps_the_selection_and_leaves_it_selected() {
        let mut editor = editor_with("hello world\n");
        press(&mut editor, "w"); // selects "hello "
        press(&mut editor, "ms");
        assert!(editor.awaiting_surround);
        press(&mut editor, "(");
        assert_eq!(editor.doc().text.to_string(), "(hello )world\n");
        let doc = editor.doc();
        assert_eq!((doc.anchor, doc.cursor), (0, 7));
        // Undo takes the whole pair back in one step.
        press(&mut editor, "u");
        assert_eq!(editor.doc().text.to_string(), "hello world\n");
    }

    #[test]
    fn a_closing_bracket_surrounds_with_the_same_pair() {
        let mut editor = editor_with("ab cd\n");
        press(&mut editor, "w"); // selects "ab "
        press(&mut editor, "ms");
        press(&mut editor, "]");
        assert_eq!(editor.doc().text.to_string(), "[ab ]cd\n");
    }

    #[test]
    fn writing_cuts_trailing_whitespace_but_never_in_markdown() {
        let mut editor = editor_named("x = 1   \ny = 2\t\nz\n", "x.py");
        strip_trailing_whitespace(&mut editor);
        assert_eq!(editor.doc().text.to_string(), "x = 1\ny = 2\nz\n");
        // One undo step, so a strip you didn't want is one `u` away.
        press(&mut editor, "u");
        assert_eq!(editor.doc().text.to_string(), "x = 1   \ny = 2\t\nz\n");

        // Two trailing spaces in markdown are a hard line break, not litter.
        let mut editor = editor_named("line  \n", "notes.md");
        strip_trailing_whitespace(&mut editor);
        assert_eq!(editor.doc().text.to_string(), "line  \n");
    }

    #[test]
    fn vertical_motion_follows_the_display_column_not_the_char_index() {
        // A tab is one character but four columns wide: `j` off a tab-indented
        // line has to land under where the cursor looked, not under char 2.
        let mut editor = editor_with("\tabc\nabcdefgh");
        editor.doc_mut().cursor = 2;
        editor.doc_mut().anchor = 2; // 'b', display column 5
        press(&mut editor, "j");
        assert_eq!(editor.doc().cursor_line_col(), (1, 5));
        press(&mut editor, "k");
        assert_eq!(editor.doc().cursor, 2);
    }

    #[test]
    fn the_goal_column_survives_a_short_line_and_a_count() {
        // Crossing a short line clamps the cursor but must not forget where the
        // column was, or coming back lands in the wrong place.
        let mut editor = editor_with("abcdefgh\nxy\nabcdefgh\nq");
        press(&mut editor, "$ 3j");
        assert_eq!(editor.doc().cursor_line_col(), (3, 0));
        press(&mut editor, "3k");
        assert_eq!(editor.doc().cursor_line_col(), (0, 7));
    }

    #[test]
    fn copy_gathers_every_cursor_and_rewinds_to_the_selection_start() {
        // The extra cursors run before the primary, and the register gets no
        // blank line between two line selections — that is what makes a
        // multi-cursor copy paste back as clean lines.
        let mut editor = editor_with("one\ntwo\nthree");
        press(&mut editor, "C V c");
        assert_eq!(editor.register, "two\none\n");
        assert_eq!(editor.doc().cursor, 0); // rewound, so `Vcp` duplicates
        assert!(!editor.extend);
    }

    #[test]
    fn a_second_copy_replaces_the_register() {
        // yy takes the line with its newline; on the last line there is none.
        let mut editor = editor_with("abc\ndef");
        press(&mut editor, "yy");
        assert_eq!(editor.register, "abc\n");
        assert_eq!(editor.doc().cursor, 0); // yy leaves the cursor alone
        press(&mut editor, "j yy");
        assert_eq!(editor.register, "def");
        assert_eq!(editor.status, "copied 3 chars");
        // And a selection copy replaces it in turn.
        press(&mut editor, "vlc");
        assert_eq!(editor.register, "de");
    }

    #[test]
    fn dd_on_the_last_line_takes_the_newline_in_front_of_it() {
        // Every other line takes its trailing newline; the last one has none,
        // so it takes the preceding one instead or leaves a blank line behind.
        let mut editor = editor_with("one\ntwo");
        press(&mut editor, "j dd");
        assert_eq!(editor.doc().text.to_string(), "one");
        assert_eq!(editor.register, "\ntwo");
        press(&mut editor, "p");
        assert_eq!(editor.doc().text.to_string(), "one\ntwo"); // and it round-trips
                                                               // A count past the end of the buffer clamps rather than panicking.
        let mut editor = editor_with("a\nb\nc\n");
        press(&mut editor, "j 5dd");
        assert_eq!(editor.doc().text.to_string(), "a");
    }

    #[test]
    fn help_shows_the_doubled_line_keys() {
        // They are armed by character, not bound in the trie, so the keys
        // column has to come from LINE_OPS or it renders blank.
        let editor = editor_with("");
        let lines = help_lines(&editor.keymaps.normal);
        let keys = |want: &str| {
            lines
                .iter()
                .find_map(|l| match l {
                    HelpLine::Entry { keys, name, .. } if name == want => Some(keys.clone()),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(keys("delete_line"), "dd  xx");
        assert_eq!(keys("change_line"), "cc");
        assert_eq!(keys("copy_line"), "yy");
        assert_eq!(keys("visual_line"), "V");
        assert_eq!(keys("copy"), "c");
    }

    /// Ignored by default: it writes the real clipboard, and clobbering what
    /// the user had copied to run the test suite is rude. `cargo test --
    /// --ignored system_clipboard` when touching `to_system_clipboard`.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn system_clipboard_gets_what_was_copied() {
        let mut editor = editor_with("hello\nworld");
        press(&mut editor, "yy");
        let out = std::process::Command::new("pbpaste").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "hello\n");
        // A named register stays inside crow.
        press(&mut editor, "j \"ax");
        let out = std::process::Command::new("pbpaste").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "hello\n");
    }

    #[test]
    fn base64_matches_the_rfc_vectors() {
        let cases = [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ];
        for (plain, encoded) in cases {
            assert_eq!(base64(plain.as_bytes()), encoded, "{plain:?}");
        }
    }

    #[test]
    fn tmux_passthrough_doubles_escapes_and_wraps_in_dcs() {
        assert_eq!(
            tmux_passthrough("\x1b]52;c;Zm9v\x07"),
            "\x1bPtmux;\x1b\x1b]52;c;Zm9v\x07\x1b\\"
        );
    }

    #[test]
    fn xx_cuts_a_line_and_x_cuts_the_selection() {
        let mut editor = editor_with("one\ntwo\nthree");
        press(&mut editor, "xx");
        assert_eq!(editor.doc().text.to_string(), "two\nthree");
        assert_eq!(editor.register, "one\n");
        // A pending x that is not doubled cancels; the next key runs normally.
        press(&mut editor, "xj");
        assert_eq!(editor.doc().text.to_string(), "two\nthree");
        assert_eq!(editor.doc().cursor_line(), 1);
        // With a selection, a single x cuts it.
        press(&mut editor, "Vx");
        assert_eq!(editor.doc().text.to_string(), "two\n");
        assert_eq!(editor.register, "three");
    }

    #[test]
    fn paste_puts_the_text_where_the_register_says() {
        // Linewise on the last line: the break goes in front of the pasted
        // text, because there is no trailing newline to paste behind.
        let mut editor = editor_with("ab");
        editor.register = "X\n".into();
        press(&mut editor, "p");
        assert_eq!(editor.doc().text.to_string(), "ab\nX");
        assert_eq!(editor.doc().cursor, 3);
        // Charwise after the last character of a line lands before the newline.
        let mut editor = editor_with("ab\ncd");
        editor.register = "XY".into();
        press(&mut editor, "$ p");
        assert_eq!(editor.doc().text.to_string(), "abXY\ncd");
        assert_eq!(editor.doc().cursor, 3); // on the last pasted char

        // Neither the insertion point nor the final cursor may split a
        // user-perceived character.
        let mut editor = editor_with("👨\u{200d}👩\u{200d}👧x");
        editor.register = "e\u{301}".into();
        press(&mut editor, "p");
        assert_eq!(
            editor.doc().text.to_string(),
            "👨\u{200d}👩\u{200d}👧e\u{301}x"
        );
        assert_eq!(editor.doc().cursor, 5); // on the e, not its combining mark
    }

    #[test]
    fn join_lines_eats_the_indent_and_stops_at_the_last_line() {
        let mut editor = editor_with("foo\n    bar\nbaz");
        press(&mut editor, "J");
        assert_eq!(editor.doc().text.to_string(), "foo bar\nbaz");
        assert_eq!(editor.doc().cursor, 3); // on the joining space
                                            // A blank line joins with nothing between, not with a stray space.
        let mut editor = editor_with("foo\n\nbar");
        press(&mut editor, "J");
        assert_eq!(editor.doc().text.to_string(), "foo\nbar");
        let mut editor = editor_with("only");
        press(&mut editor, "J");
        assert_eq!(editor.doc().text.to_string(), "only");
    }

    #[test]
    fn dep_upgrade_rewrites_the_version_and_nothing_else() {
        // Each ecosystem writes its version differently, and only the digits
        // are ours to touch: go.mod keeps its `v`, npm keeps its caret, and a
        // Cargo inline table keeps everything but the number.
        let mut editor = editor_with("module x\n\nrequire golang.org/x/tools v0.29.0\n");
        editor.doc_mut().path = Some("go.mod".into());
        editor.dep_info.insert(
            (crate::deps::Kind::Go, "golang.org/x/tools".into()),
            (Some("0.29.0".into()), Some("0.30.0".into())),
        );
        press(&mut editor, "jj");
        (find("dep_upgrade").unwrap().func)(&mut editor);
        assert_eq!(
            editor.doc().text.to_string(),
            "module x\n\nrequire golang.org/x/tools v0.30.0\n"
        );

        let mut editor =
            editor_with("{\n  \"dependencies\": {\n    \"react\": \"^18.2.0\"\n  }\n}\n");
        editor.doc_mut().path = Some("package.json".into());
        editor.dep_info.insert(
            (crate::deps::Kind::Npm, "react".into()),
            (Some("18.2.0".into()), Some("19.0.0".into())),
        );
        press(&mut editor, "jj");
        (find("dep_upgrade").unwrap().func)(&mut editor);
        assert_eq!(
            editor.doc().text.to_string(),
            "{\n  \"dependencies\": {\n    \"react\": \"^19.0.0\"\n  }\n}\n"
        );

        let mut editor = editor_with(
            "[dependencies]\ncrossterm = { version = \"0.27.0\", features = [\"event-stream\"] }\n",
        );
        editor.doc_mut().path = Some("Cargo.toml".into());
        editor.dep_info.insert(
            (crate::deps::Kind::Cargo, "crossterm".into()),
            (Some("0.27.0".into()), Some("0.29.0".into())),
        );
        press(&mut editor, "j");
        (find("dep_upgrade").unwrap().func)(&mut editor);
        assert_eq!(
            editor.doc().text.to_string(),
            "[dependencies]\ncrossterm = { version = \"0.29.0\", features = [\"event-stream\"] }\n"
        );
    }

    #[test]
    fn dep_upgrade_refuses_without_touching_the_buffer() {
        // Every refusal is silent apart from the status line, so a wrong guard
        // would show up as a corrupted manifest rather than an error.
        let before = "[dependencies]\nropey = \"1.6.0\"\n";
        let mut editor = editor_with(before);
        (find("dep_upgrade").unwrap().func)(&mut editor);
        assert_eq!(editor.status, "not a package manifest");

        editor.doc_mut().path = Some("Cargo.toml".into());
        (find("dep_upgrade").unwrap().func)(&mut editor);
        assert_eq!(editor.status, "no dependency on this line"); // the [dependencies] header

        press(&mut editor, "j");
        (find("dep_upgrade").unwrap().func)(&mut editor);
        assert_eq!(editor.status, "no version info for ropey (still fetching?)");

        editor.dep_info.insert(
            (crate::deps::Kind::Cargo, "ropey".into()),
            (Some("1.6.0".into()), Some("1.6.0".into())),
        );
        (find("dep_upgrade").unwrap().func)(&mut editor);
        assert_eq!(editor.status, "ropey is already 1.6.0");
        assert_eq!(editor.doc().text.to_string(), before);
    }

    #[test]
    fn format_buffer_says_so_when_there_is_no_formatter() {
        // The two `None` paths: no file at all, and a file whose extension no
        // formatter claims. Neither is an error and neither touches the buffer.
        let mut editor = editor_with("x");
        (find("format_buffer").unwrap().func)(&mut editor);
        assert_eq!(
            editor.status,
            "no formatter for this buffer (see [fmt] in crow.toml)"
        );
        editor.doc_mut().path = Some("notes.zzz".into());
        editor.set_status("");
        (find("format_buffer").unwrap().func)(&mut editor);
        assert_eq!(
            editor.status,
            "no formatter for this buffer (see [fmt] in crow.toml)"
        );
        assert_eq!(editor.doc().text.to_string(), "x");
    }

    /// A `{tmp}` formatter (`oxigen fmt`) rewrites the file it is handed and
    /// prints something else on stdout. The new buffer has to be read back
    /// from that file — taking stdout would replace the code with a message.
    #[cfg(unix)]
    #[test]
    fn a_tmp_formatter_is_read_back_from_its_file() {
        use std::os::unix::fs::PermissionsExt;

        // The `[fmt]` overrides are global; this is the lock every test that
        // swaps them shares.
        let _guard = crate::theme::TEST_LOCK.lock().unwrap();
        let dir = std::env::temp_dir();
        let script = dir.join("crow-tmp-fmt-test.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\ntr a-z A-Z < \"$1\" > \"$1.up\" && mv \"$1.up\" \"$1\"\necho 'Formatted 1 file'\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::config::apply(&crate::config::Config {
            fmt: vec![("crowtest".into(), format!("{} {{tmp}}", script.display()))],
            ..crate::config::Config::default()
        });

        let mut editor = editor_with("hello");
        editor.doc_mut().path = Some(dir.join("never-written.crowtest"));
        (find("format_buffer").unwrap().func)(&mut editor);
        assert_eq!(editor.status, "formatted");
        assert_eq!(editor.doc().text.to_string(), "HELLO");
        let copy = dir.join(format!("crow-fmt-{}.crowtest", std::process::id()));
        assert!(!copy.exists(), "the temp copy outlived the format");
        let _ = std::fs::remove_file(&script);
    }

    #[test]
    fn bare_d_with_extra_cursors_deletes_a_char_each_instead_of_arming_dd() {
        let mut editor = editor_with("abc\ndef");
        press(&mut editor, "C d");
        assert_eq!(editor.doc().text.to_string(), "bc\nef");
        assert_eq!(editor.register, "d\na");
        assert!(editor.pending_line_op.is_none());
        // The count stops at the end of each cursor's own line.
        let mut editor = editor_with("ab\ncd");
        press(&mut editor, "C 5d");
        assert_eq!(editor.doc().text.to_string(), "\n");
    }

    #[test]
    fn word_motions_stop_at_punctuation_and_the_buffer_edges() {
        let mut doc = Document::empty();
        doc.text = ropey::Rope::from_str("foo.bar baz");
        assert_eq!(
            (
                next_word_start(&doc, 0, false),
                next_word_start(&doc, 3, false),
                next_word_start(&doc, 4, false)
            ),
            (3, 4, 8)
        );
        assert_eq!(
            (
                prev_word_start(&doc, 8, false),
                prev_word_start(&doc, 4, false),
                prev_word_start(&doc, 0, false)
            ),
            (4, 3, 0)
        );
        assert_eq!(
            (
                word_end(&doc, 0, false),
                word_end(&doc, 2, false),
                word_end(&doc, 10, false)
            ),
            (2, 3, 10)
        );
        // `e` on the last word of the buffer still takes its final character.
        let mut editor = editor_with("foo");
        press(&mut editor, "ed");
        assert_eq!(editor.doc().text.to_string(), "");
    }
}

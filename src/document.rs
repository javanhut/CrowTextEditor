//! A single open buffer: its text, its cursor, its undo history, and its
//! scroll position.

use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ropey::{Rope, RopeSlice};

use crate::config::tab_width;
use crate::position::{self};
use crate::transaction::Transaction;

/// One reversible step in the undo history.
///
/// Entries carry a `group` id. Undo pops every entry sharing the id of the
/// entry on top, which is how a whole insert-mode session collapses into a
/// single undo step without having to compose transactions.
struct HistoryEntry {
    forward: Transaction,
    inverse: Transaction,
    cursor_before: usize,
    cursor_after: usize,
    /// The other cursors before the edit, so undo brings back the whole
    /// fleet; redo maps them through `forward`.
    extra_before: Vec<usize>,
    group: usize,
}

/// One edit as the language server wants to hear about it: a range in the
/// text as the server last saw it, in (line, UTF-16 column), and what replaces
/// it. Changes are logged in the order they must be applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspChange {
    pub start: (usize, usize),
    pub end: (usize, usize),
    pub text: String,
}

/// More logged changes than this and a full resync is cheaper to send.
const LSP_LOG_CAP: usize = 2000;

/// Undo entries kept in the persistent undo file; older ones are dropped.
const UNDO_FILE_ENTRIES: usize = 1000;

pub struct Document {
    pub text: Rope,
    pub path: Option<PathBuf>,
    /// Canonical cursor position: a char index into `text`.
    pub cursor: usize,
    /// Other end of the selection. Equal to `cursor` when nothing is selected;
    /// selecting motions leave it behind, everything else drags it along.
    pub anchor: usize,
    /// Non-primary selections, as (anchor, cursor) pairs. Every transaction
    /// remaps them in `apply`, so they survive edits made by any cursor.
    pub extra: Vec<(usize, usize)>,
    /// Tab stops of an expanded snippet still to visit, in order; each holds
    /// the ranges one stop covers (several when the stop is mirrored). They
    /// ride through edits like `extra` does.
    pub snippet: Vec<Vec<(usize, usize)>>,
    /// The selections are a snippet placeholder, which typing replaces.
    pub placeholder: bool,
    /// Where the closers are that autoclose put in during this insert session
    /// and nobody has typed over since: the ones that are crow's to move.
    pub auto_closers: Vec<usize>,
    /// The file was at least `config::large_file_bytes()` when opened: it
    /// is edited as plain text, with every per-file extra that costs time
    /// in proportion to its size left off.
    pub large: bool,
    /// What the project's `.editorconfig` says about this file.
    pub editorconfig: crate::editorconfig::Settings,
    /// Inlay hints from the language server: (char position, label).
    pub inlay_hints: Vec<(usize, String)>,
    /// Semantic tokens from the language server as (start, end, group) char
    /// spans, painted over tree-sitter's colors.
    pub semantic: Vec<(usize, usize, u8)>,
    /// The revision inlay hints and semantic tokens were last asked for.
    pub decorated: Option<u64>,
    /// A refactor buffer's root and its lines' origins (`editor/refactor.rs`).
    pub refactor: Option<(PathBuf, Vec<crate::editor::refactor::RefactorLine>)>,
    /// Closed folds, as a char position in the header line and one in the
    /// fold's last line; the lines after the header through the last are
    /// hidden. Positions, not line numbers, so they ride through edits.
    pub folds: Vec<(usize, usize)>,
    /// Tree-sitter state, when the file's language has a grammar.
    pub syntax: Option<crate::syntax::Syntax>,
    /// `syntax` is stale and must be rebuilt before anything reads it.
    syntax_dirty: bool,
    /// Bumped on every text change; lets the LSP layer notice edits.
    pub revision: u64,
    /// Sticky display column for vertical motion, so moving down through a
    /// short line and back out does not lose the original column.
    pub goal_col: Option<usize>,
    pub modified: bool,
    /// The file on disk ends its lines with `\r\n`. The rope only ever holds
    /// `\n` — every column, motion and LSP position assumes that — and the
    /// `\r`s are put back on the way out, in `save`.
    pub crlf: bool,
    /// The file's mtime as we last saw it — stamped when we read it and again
    /// after each of our own writes. `None` means there was no file, or the
    /// filesystem would not say. A write refuses when disk disagrees, which is
    /// how a `git checkout` under an open buffer stops being silent data loss.
    pub disk_mtime: Option<SystemTime>,
    /// An mtime we've already told the user about, so a modified buffer whose
    /// file changed on disk is flagged once rather than on every check.
    pub disk_conflict: Option<SystemTime>,

    /// Edits since the language server was last synced (see `LspChange`),
    /// starting from revision `lsp_base`. `lsp_overflow` means the log was
    /// abandoned and the next sync must send the whole text.
    lsp_log: Vec<LspChange>,
    lsp_base: u64,
    lsp_overflow: bool,

    /// The revision last written to this buffer's swap file.
    pub swap_revision: u64,
    /// An earlier session left a swap file here that differs from the file.
    pub swap_found: bool,
    /// The user has been told about `swap_found`.
    pub swap_notified: bool,

    /// Change markers against the last ivaldi seal.
    pub vcs: crate::vcs::DocState,

    /// First visible line.
    pub view_line: usize,
    /// Visual row of `view_line` drawn first. Always 0 without soft wrap; with
    /// it, a single line can be taller than the screen (one markdown paragraph
    /// on one line), so the viewport has to be able to start inside a line.
    pub view_row: usize,
    /// Horizontal scroll, in display columns.
    pub view_col: usize,

    history: Vec<HistoryEntry>,
    redo_stack: Vec<HistoryEntry>,
    group: usize,
    /// `history.len()` when the text last matched disk; `None` once an edit
    /// made after undoing past that point threw it away. Undo and redo land
    /// back on it, which is how they know the buffer is clean again.
    saved_at: Option<usize>,
}

impl Document {
    pub fn empty() -> Self {
        Document {
            text: Rope::new(),
            path: None,
            cursor: 0,
            anchor: 0,
            extra: Vec::new(),
            snippet: Vec::new(),
            placeholder: false,
            auto_closers: Vec::new(),
            folds: Vec::new(),
            refactor: None,
            large: false,
            editorconfig: crate::editorconfig::Settings::default(),
            inlay_hints: Vec::new(),
            semantic: Vec::new(),
            decorated: None,
            syntax: None,
            syntax_dirty: false,
            revision: 0,
            goal_col: None,
            modified: false,
            crlf: false,
            disk_mtime: None,
            disk_conflict: None,
            lsp_log: Vec::new(),
            lsp_base: 0,
            lsp_overflow: false,
            swap_revision: 0,
            swap_found: false,
            swap_notified: false,
            vcs: crate::vcs::DocState::default(),
            view_line: 0,
            view_row: 0,
            view_col: 0,
            history: Vec::new(),
            redo_stack: Vec::new(),
            group: 0,
            saved_at: Some(0),
        }
    }

    pub fn open(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let large =
            std::fs::metadata(&path).is_ok_and(|m| m.len() >= crate::config::large_file_bytes());
        let (text, crlf) = if path.exists() {
            let raw = Rope::from_reader(BufReader::new(File::open(&path)?))?;
            if is_crlf(&raw) {
                (Rope::from_str(&raw.to_string().replace("\r\n", "\n")), true)
            } else {
                (raw, false)
            }
        } else {
            (Rope::new(), false)
        };
        // Stamp after the read, never before: a write that lands in between
        // then looks like a mismatch and gets caught, rather than being read
        // over and silently blessed.
        let editorconfig = crate::editorconfig::for_file(&path);
        // A new file takes the project's line endings; an existing one
        // keeps its own rather than being rewritten whole on the next save.
        let crlf = crlf || (!path.exists() && editorconfig.crlf == Some(true));
        let mut doc = Document {
            text,
            crlf,
            large,
            editorconfig,
            disk_mtime: disk_mtime(&path),
            path: Some(path),
            ..Document::empty()
        };
        doc.refresh_syntax();
        if crate::config::persistent_undo() && !large {
            doc.load_undo();
        }
        doc.saved_at = Some(doc.history.len());
        if crate::config::swap_files() && !large {
            match doc.read_swap() {
                Some(swapped) if doc.text != swapped.as_str() => doc.swap_found = true,
                Some(_) => doc.remove_swap(), // nothing it could restore
                None => {}
            }
        }
        Ok(doc)
    }

    /// Re-read the file from disk as one undoable edit, so a reload you
    /// didn't want is a `u` away and cursors outside the changed stretch stay
    /// where they were. False when disk and buffer already agree.
    pub fn reload(&mut self) -> std::io::Result<bool> {
        let path = self
            .path
            .clone()
            .ok_or_else(|| std::io::Error::other("buffer has no filename"))?;
        let mut new = std::fs::read_to_string(&path)?;
        let mtime = disk_mtime(&path);
        self.crlf = is_crlf(&Rope::from_str(&new));
        if self.crlf {
            new = new.replace("\r\n", "\n");
        }
        let changed = self.replace_all(&new);
        self.mark_clean();
        self.disk_mtime = mtime;
        self.disk_conflict = None;
        Ok(changed)
    }

    /// Make the buffer read `new`, as one undo step touching only the stretch
    /// that differs. False when it already did.
    pub fn replace_all(&mut self, new: &str) -> bool {
        // Both sides are walked as iterators — forwards from the start, then
        // backwards from the end — so a reload costs one pass over the text
        // rather than a `Vec<char>` copy of the whole file on each side.
        let old_len = self.text.len_chars();
        let new_len = new.chars().count();
        let prefix = self
            .text
            .chars()
            .zip(new.chars())
            .take_while(|&(a, b)| a == b)
            .count();
        if prefix == old_len && prefix == new_len {
            return false;
        }
        // The shared tail, stopping before it can overlap the shared head.
        let mut suffix = 0;
        let longest = (old_len - prefix).min(new_len - prefix);
        let mut old_back = self.text.chars_at(old_len);
        let mut new_back = new.chars().rev();
        while suffix < longest {
            match (old_back.prev(), new_back.next()) {
                (Some(a), Some(b)) if a == b => suffix += 1,
                _ => break,
            }
        }
        let inserted: String = new
            .chars()
            .skip(prefix)
            .take(new_len - suffix - prefix)
            .collect();
        self.commit_undo_group();
        let tx = Transaction::change(&self.text, [(prefix, old_len - suffix, Some(inserted))]);
        // Positions at the start of the changed stretch stay there rather
        // than being pushed past the new text.
        let (cursor, anchor) = (tx.map_pos(self.cursor, true), tx.map_pos(self.anchor, true));
        self.apply(tx, cursor);
        self.anchor = anchor.min(self.text.len_chars());
        self.clamp_cursor(false);
        self.commit_undo_group();
        true
    }

    /// Ask for a from-scratch parse (no tree yet, or a new language). Deferred
    /// to `settle_syntax`, because it is a whole-file pass; edits to a buffer
    /// that already has a tree go through `edit_syntax` instead.
    pub fn refresh_syntax(&mut self) {
        self.syntax_dirty = true;
    }

    /// Whether a reparse is owed.
    pub fn syntax_stale(&self) -> bool {
        self.syntax_dirty
    }

    /// Rebuild the coloring if it is stale. Called once per frame, and by the
    /// one command that reads the tree rather than the spans.
    pub fn settle_syntax(&mut self) {
        if !self.syntax_dirty {
            return;
        }
        self.syntax_dirty = false;
        if self.large {
            self.syntax = None;
            return;
        }
        let cached = self.syntax.as_ref().and_then(|s| s.config);
        self.syntax = crate::syntax::highlight(self.path.as_deref(), &self.text, cached);
    }

    /// Reparse after an edit, reusing the tree we already have.
    ///
    /// This is the difference between typing in a big file feeling instant and
    /// feeling like a modem: a full reparse is O(file), an edited one is
    /// O(change). The spans are only marked stale here — they get recollected
    /// for whatever is on screen, in `highlight_range`.
    fn edit_syntax(&mut self, before: &Rope, range: Option<(usize, usize, usize)>) {
        let Some((start, old_end, new_end)) = range else {
            return;
        };
        let mut syntax = self.syntax.take();
        match syntax.as_mut() {
            Some(s) => {
                s.dirty = true;
                if let (Some(config), Some(tree)) = (s.config, s.tree.as_mut()) {
                    tree.edit(&crate::syntax::input_edit(
                        before, &self.text, start, old_end, new_end,
                    ));
                    // A failed reparse leaves the edited tree in place: its
                    // ranges are still right, only its shape is stale.
                    if let Some(new) = crate::syntax::parse_tree(config, &self.text, Some(tree)) {
                        s.tree = Some(new);
                    }
                }
                self.syntax = syntax;
            }
            // No syntax yet (a scratch buffer that just got a path): try again.
            None => self.refresh_syntax(),
        }
    }

    /// Collect highlight spans for the lines `first..=last`, if they aren't
    /// covered already. Called once per frame, before drawing.
    pub fn highlight_range(&mut self, first_line: usize, last_line: usize) {
        let Some(mut syntax) = self.syntax.take() else {
            return;
        };
        let lines = self.text.len_lines();
        let from = self.text.line_to_char(first_line.min(lines - 1));
        // `min(lines)` would be out of range; the text's end is the same
        // thing and keeps the last line — which has no line after it to
        // borrow an end from — inside the range that gets coloured.
        let to = if last_line + 1 >= lines {
            self.text.len_chars()
        } else {
            self.text.line_to_char(last_line + 1)
        };
        syntax.update(&self.text, from, to.max(from));
        self.syntax = Some(syntax);
    }

    /// Write the buffer out, unless the file moved underneath us.
    ///
    /// Every write in the editor funnels through here — `:w`, `:wq`, `<space>w`,
    /// `C-s` — so the staleness check lives here once instead of at each caller.
    /// Format-on-save filters the rope through a subprocess without touching the
    /// file, so our own formatting never trips the guard.
    ///
    /// `force` is the `:w!` escape hatch, for when the user has looked and
    /// decided their buffer wins.
    pub fn save(&mut self, force: bool) -> std::io::Result<()> {
        let path = self
            .path
            .clone()
            .ok_or_else(|| std::io::Error::other("buffer has no filename"))?;
        // Only refuse when disk positively contradicts the stamp: a missing or
        // unreadable file has nothing to clobber, and a false refusal traps a
        // buffer just as badly as a clobber loses one.
        let now = disk_mtime(&path);
        if !force && now.is_some() && now != self.disk_mtime {
            return Err(std::io::Error::other(
                "file changed on disk since read — use :w! to overwrite",
            ));
        }
        let wrote = save_atomically(&path, &self.text, self.crlf);
        // Re-stamp either way: the in-place fallback may have truncated the
        // file, and a failed write there is *our* mark on disk; leaving the
        // old stamp would make every later save blame an external process.
        self.disk_mtime = disk_mtime(&path);
        wrote?;
        self.mark_saved();
        Ok(())
    }

    /// The text is what its destination holds now.
    pub fn mark_clean(&mut self) {
        self.modified = false;
        self.saved_at = Some(self.history.len());
    }

    fn mark_saved(&mut self) {
        self.mark_clean();
        self.disk_conflict = None;
        // Our own text is on disk now, so our swap file has done its job —
        // but one holding an earlier session's work keeps it until `:recover`
        // or `:recover!` says what to do with it.
        if !self.swap_found {
            self.remove_swap();
        }
        if crate::config::persistent_undo() && !self.large {
            self.save_undo();
        }
    }

    /// `:w <path>`. Refusing has to happen *before* the buffer is retargeted:
    /// a rejected save that already moved `path` would leave the buffer pointing
    /// at a file it never wrote, and aim the `:w!` retry at the wrong one.
    pub fn save_as(&mut self, path: impl AsRef<Path>, force: bool) -> std::io::Result<()> {
        let path = path.as_ref().to_path_buf();
        if same_file(self.path.as_deref(), &path) {
            return self.save(force); // `:w ./notes.txt` on notes.txt is just `:w`
        }
        if !force && path.exists() {
            return Err(std::io::Error::other("file exists — use :w! to overwrite"));
        }
        // Keep the original filename, settings, and recovery file until the
        // destination is safely written. I/O can fail even after preflight.
        save_atomically(&path, &self.text, self.crlf)?;
        // The swap file belongs to the file we are leaving, not the one we
        // just wrote; `mark_saved` below removes the new path's.
        self.remove_swap();
        self.editorconfig = crate::editorconfig::for_file(&path);
        self.disk_mtime = disk_mtime(&path);
        self.path = Some(path);
        self.swap_revision = 0;
        self.refresh_syntax();
        self.mark_saved();
        Ok(())
    }

    /// Re-read the mtime after something we ran rewrote the file in place — an
    /// in-place `[fmt]` command, say. Ours, not an external edit, so the guard
    /// must not flag it.
    pub fn restamp(&mut self) {
        self.disk_mtime = self.path.as_deref().and_then(disk_mtime);
    }

    /// Disk still holds what we last read or wrote. Only then may a rewrite
    /// we caused be blessed with `restamp`: otherwise it would also bless
    /// whatever external change got there first.
    pub fn disk_in_sync(&self) -> bool {
        self.path.as_deref().and_then(disk_mtime) == self.disk_mtime
    }

    pub fn name(&self) -> String {
        if self.refactor.is_some() {
            return "[refactor]".to_string();
        }
        self.path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "[no name]".to_string())
    }

    // ---- line geometry -----------------------------------------------------

    /// Number of lines, not counting the phantom empty line ropey reports after
    /// a trailing newline.
    pub fn line_count(&self) -> usize {
        let n = self.text.len_lines();
        if n > 1 && self.text.line(n - 1).len_chars() == 0 {
            n - 1
        } else {
            n
        }
    }

    pub fn line(&self, idx: usize) -> RopeSlice<'_> {
        self.text.line(idx)
    }

    /// Length of a line in chars, excluding its line ending.
    pub fn line_len(&self, idx: usize) -> usize {
        if idx >= self.text.len_lines() {
            return 0;
        }
        position::line_len_without_newline(self.text.line(idx))
    }

    pub fn cursor_line(&self) -> usize {
        let idx = self
            .text
            .char_to_line(self.cursor.min(self.text.len_chars()));
        // A cursor sitting just past a trailing newline lands on the phantom
        // final line ropey reports; pull it back onto a real one.
        idx.min(self.line_count().saturating_sub(1))
    }

    /// Cursor as (line, char offset within line).
    pub fn cursor_line_col(&self) -> (usize, usize) {
        let line = self.cursor_line();
        let line_start = self.text.line_to_char(line);
        (line, self.cursor - line_start)
    }

    /// Screen rows a line takes. `wrap` is the soft-wrap width, or `None` when
    /// long lines scroll sideways instead — then every line is one row.
    pub fn visual_rows(&self, line: usize, wrap: Option<usize>) -> usize {
        if !self.folds.is_empty() && self.hidden(line) {
            return 0;
        }
        match wrap {
            Some(w) => position::wrap_offsets(self.line(line), w, tab_width()).len(),
            None => 1,
        }
    }

    /// The cursor as (line, visual row within that line, display column within
    /// that row). Without wrapping the row is always 0 and the column is the
    /// line's own display column.
    pub fn cursor_visual(&self, wrap: Option<usize>) -> (usize, usize, usize) {
        self.position_visual(self.cursor, wrap)
    }

    /// Any document position in the same coordinates as `cursor_visual`.
    pub fn position_visual(&self, pos: usize, wrap: Option<usize>) -> (usize, usize, usize) {
        let pos = pos.min(self.text.len_chars());
        let line = self.text.char_to_line(pos);
        let col = pos - self.line_start(line);
        let slice = self.line(line);
        let Some(width) = wrap else {
            return (
                line,
                0,
                position::char_to_display_col(slice, col, tab_width()),
            );
        };
        let offsets = position::wrap_offsets(slice, width, tab_width());
        let row = offsets.partition_point(|&o| o <= col).saturating_sub(1);
        (
            line,
            row,
            position::display_col_between(slice, offsets[row], col, tab_width()),
        )
    }

    // ---- folds --------------------------------------------------------------

    /// The closed folds as (header line, last line).
    fn fold_lines(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        let len = self.text.len_chars();
        self.folds.iter().map(move |&(h, e)| {
            (
                self.text.char_to_line(h.min(len)),
                self.text.char_to_line(e.min(len)),
            )
        })
    }

    /// A closed fold hides `line`.
    pub fn hidden(&self, line: usize) -> bool {
        self.fold_lines().any(|(h, e)| h < line && line <= e)
    }

    /// The line drawn after `line`: the one past the closed fold it heads.
    pub fn next_line(&self, line: usize) -> usize {
        self.fold_lines()
            .filter(|&(h, _)| h == line)
            .map(|(_, e)| e)
            .max()
            .unwrap_or(line)
            + 1
    }

    /// The line drawn in `line`'s place: the header of the outermost closed
    /// fold hiding it, else itself.
    pub fn visible_line(&self, line: usize) -> usize {
        self.fold_lines()
            .filter(|&(h, e)| h < line && line <= e)
            .map(|(h, _)| h)
            .min()
            .unwrap_or(line)
    }

    /// The line drawn before `line`.
    pub fn prev_line(&self, line: usize) -> usize {
        self.visible_line(line.saturating_sub(1))
    }

    /// Open every fold hiding `line`. False when none did.
    pub fn open_folds_at(&mut self, line: usize) -> bool {
        let len = self.text.len_chars();
        let before = self.folds.len();
        let text = &self.text;
        self.folds.retain(|&(h, e)| {
            !(text.char_to_line(h.min(len)) < line && line <= text.char_to_line(e.min(len)))
        });
        self.folds.len() != before
    }

    /// Open the folds `line` heads. False when it heads none.
    pub fn open_folds_headed(&mut self, line: usize) -> bool {
        let len = self.text.len_chars();
        let before = self.folds.len();
        let text = &self.text;
        self.folds
            .retain(|&(h, _)| text.char_to_line(h.min(len)) != line);
        self.folds.len() != before
    }

    /// Visual rows from `(line, row)` `a` forward to `b`, where `a <= b`.
    pub fn rows_forward(&self, wrap: Option<usize>, a: (usize, usize), b: (usize, usize)) -> usize {
        let mut n = 0isize;
        for l in a.0..b.0.min(self.line_count()) {
            n += self.visual_rows(l, wrap) as isize;
        }
        (n + b.1 as isize - a.1 as isize).max(0) as usize
    }

    /// Step the viewport `n` visual rows: down when positive, up when negative.
    pub fn scroll_view(&mut self, wrap: Option<usize>, n: isize) {
        let last = self.line_count().saturating_sub(1);
        self.view_line = self.visible_line(self.view_line);
        for _ in 0..n.unsigned_abs() {
            if n > 0 {
                let next = self.next_line(self.view_line);
                if self.view_row + 1 < self.visual_rows(self.view_line, wrap) {
                    self.view_row += 1;
                } else if next <= last {
                    self.view_line = next;
                    self.view_row = 0;
                } else {
                    break;
                }
            } else if self.view_row > 0 {
                self.view_row -= 1;
            } else if self.view_line > 0 {
                self.view_line = self.prev_line(self.view_line);
                self.view_row = self.visual_rows(self.view_line, wrap).saturating_sub(1);
            } else {
                break;
            }
        }
    }

    /// Cursor as (line, display column).
    pub fn cursor_display(&self) -> (usize, usize) {
        let (line, col) = self.cursor_line_col();
        (
            line,
            position::char_to_display_col(self.text.line(line), col, tab_width()),
        )
    }

    pub fn line_start(&self, line: usize) -> usize {
        self.text.line_to_char(line)
    }

    pub fn line_end(&self, line: usize) -> usize {
        self.line_start(line) + self.line_len(line)
    }

    /// Clamp the cursor into a valid position.
    ///
    /// In normal mode the cursor sits *on* a character, so it stops one short
    /// of the line end. In insert mode it sits *between* characters and may sit
    /// past the last one.
    pub fn clamp_cursor(&mut self, allow_past_end: bool) {
        let max = self.text.len_chars();
        if self.cursor > max {
            self.cursor = max;
        }
        let line = self.cursor_line();
        let start = self.line_start(line);
        let len = self.line_len(line);
        let limit = if allow_past_end || len == 0 {
            len
        } else {
            len - 1
        };
        if self.cursor > start + limit {
            self.cursor = start + limit;
        }
    }

    // ---- editing -----------------------------------------------------------

    /// Apply a transaction and record it in the undo history.
    pub fn apply(&mut self, tx: Transaction, new_cursor: usize) {
        if tx.is_empty() {
            self.cursor = new_cursor;
            return;
        }

        let inverse = tx.invert(&self.text);
        let cursor_before = self.cursor;
        let extra_before = self.extra.iter().map(|&(_, c)| c).collect();
        let range = tx.changed_range();
        let before = self.text.clone(); // ropes are copy-on-write: this is cheap
        self.log_lsp(&tx);

        tx.apply(&mut self.text);
        self.cursor = new_cursor.min(self.text.len_chars());
        self.anchor = self.cursor;
        // Every other cursor rides through the edit via position mapping.
        for (a, c) in &mut self.extra {
            *a = tx.map_pos(*a, false);
            *c = tx.map_pos(*c, false);
        }
        self.remap(&tx);
        self.modified = true;
        self.goal_col = None;

        // Editing after undoing past the save point: that text is no longer
        // reachable by undo or redo.
        if self.saved_at.is_some_and(|s| s > self.history.len()) {
            self.saved_at = None;
        }
        self.history.push(HistoryEntry {
            forward: tx,
            inverse,
            cursor_before,
            cursor_after: self.cursor,
            extra_before,
            group: self.group,
        });
        self.redo_stack.clear();
        self.revision += 1;
        self.edit_syntax(&before, range);
    }

    /// Carry every stored position through `tx`: anything that has to stay on
    /// its text, whichever way the text changed (an edit, an undo, a redo).
    /// Syntax spans aren't here: every edit marks them stale and they are
    /// recollected before the next frame reads them.
    fn remap(&mut self, tx: &Transaction) {
        for (p, _) in &mut self.inlay_hints {
            *p = tx.map_pos(*p, false);
        }
        for (start, end, _) in &mut self.semantic {
            *start = tx.map_pos(*start, true);
            *end = tx.map_pos(*end, false);
        }
        self.semantic.retain(|&(start, end, _)| start < end);
        for (h, e) in &mut self.folds {
            *h = tx.map_pos(*h, false);
            *e = tx.map_pos(*e, false);
        }
        if !self.folds.is_empty() {
            let text = &self.text;
            self.folds
                .retain(|&(h, e)| text.char_to_line(h) < text.char_to_line(e));
        }
        // One that the edit took out, even to put the same back, is gone.
        self.auto_closers = std::mem::take(&mut self.auto_closers)
            .into_iter()
            .map(|p| (tx.map_pos(p, false), tx.map_pos(p + 1, true)))
            .filter_map(|(start, end)| (end == start + 1).then_some(start))
            .collect();
        // Snippet stops grow with what is typed at their edges.
        for (a, c) in self.snippet.iter_mut().flatten() {
            *a = tx.map_pos(*a, true);
            *c = tx.map_pos(*c, false);
        }
    }

    /// Close the current undo group. The next edit starts a new one.
    ///
    /// Called when leaving insert mode, so a burst of typing undoes as a unit.
    pub fn commit_undo_group(&mut self) {
        if self
            .history
            .last()
            .is_some_and(|entry| entry.group == self.group)
        {
            self.group += 1;
        }
    }

    pub fn undo(&mut self) -> bool {
        let target = match self.history.last() {
            Some(entry) => entry.group,
            None => return false,
        };
        while self
            .history
            .last()
            .is_some_and(|entry| entry.group == target)
        {
            let entry = self.history.pop().unwrap();
            let before = self.text.clone();
            let range = entry.inverse.changed_range();
            self.log_lsp(&entry.inverse);
            entry.inverse.apply(&mut self.text);
            self.remap(&entry.inverse);
            self.edit_syntax(&before, range);
            let len = self.text.len_chars();
            self.cursor = entry.cursor_before.min(len);
            self.anchor = self.cursor;
            self.extra = entry
                .extra_before
                .iter()
                .map(|&c| (c.min(len), c.min(len)))
                .collect();
            self.redo_stack.push(entry);
        }

        self.dedupe_cursors();
        self.auto_closers.clear();
        self.modified = self.saved_at != Some(self.history.len());
        self.goal_col = None;
        // Any further edit must not join the group we just undid.
        self.group += 1;
        self.revision += 1;
        true
    }

    pub fn redo(&mut self) -> bool {
        let target = match self.redo_stack.last() {
            Some(entry) => entry.group,
            None => return false,
        };

        while self
            .redo_stack
            .last()
            .is_some_and(|entry| entry.group == target)
        {
            let entry = self.redo_stack.pop().unwrap();
            let before = self.text.clone();
            let range = entry.forward.changed_range();
            self.log_lsp(&entry.forward);
            entry.forward.apply(&mut self.text);
            self.remap(&entry.forward);
            self.edit_syntax(&before, range);
            let len = self.text.len_chars();
            self.cursor = entry.cursor_after.min(len);
            self.anchor = self.cursor;
            self.extra = entry
                .extra_before
                .iter()
                .map(|&c| entry.forward.map_pos(c, false).min(len))
                .map(|c| (c, c))
                .collect();
            self.history.push(entry);
        }

        self.dedupe_cursors();
        self.auto_closers.clear();
        self.modified = self.saved_at != Some(self.history.len());
        self.goal_col = None;
        self.revision += 1;
        true
    }

    // ---- language-server sync ----------------------------------------------

    /// Record `tx` in the change log, in the coordinates of the text it is
    /// about to be applied to. A multi-cursor transaction logs its changes
    /// last-first: each one then only moves text after the ones still to come,
    /// so all of them can be stated against the same original text.
    fn log_lsp(&mut self, tx: &Transaction) {
        if self.lsp_overflow {
            return;
        }
        let changes = tx.changes();
        if self.lsp_log.len() + changes.len() > LSP_LOG_CAP {
            self.lsp_overflow = true;
            self.lsp_log.clear();
            return;
        }
        let text = &self.text;
        let at = |pos: usize| {
            let line = text.char_to_line(pos);
            let col = text.char_to_utf16_cu(pos) - text.char_to_utf16_cu(text.line_to_char(line));
            (line, col)
        };
        for (from, to, inserted) in changes.into_iter().rev() {
            self.lsp_log.push(LspChange {
                start: at(from),
                end: at(to),
                text: inserted,
            });
        }
    }

    /// The edits since the server was synced at `synced_revision`, if the log
    /// covers exactly that span; `None` means send the whole text. Either way
    /// the log restarts from the current revision.
    pub fn take_lsp_changes(&mut self, synced_revision: u64) -> Option<Vec<LspChange>> {
        let usable = !self.lsp_overflow && self.lsp_base == synced_revision;
        let log = std::mem::take(&mut self.lsp_log);
        self.reset_lsp_log();
        usable.then_some(log)
    }

    /// The server has just been sent the whole text.
    pub fn reset_lsp_log(&mut self) {
        self.lsp_log.clear();
        self.lsp_overflow = false;
        self.lsp_base = self.revision;
    }

    // ---- persistent undo ----------------------------------------------------

    /// Write the undo history beside nothing: into the state dir, keyed by
    /// the file's path and stamped with a hash of the text it applies to.
    fn save_undo(&self) {
        let Some(file) = self.path.as_deref().and_then(state_file("undo", "")) else {
            return;
        };
        if self.history.is_empty() && self.redo_stack.is_empty() {
            let _ = std::fs::remove_file(&file);
            return;
        }
        let entry = |e: &HistoryEntry| {
            serde_json::json!({
                "f": e.forward.to_json(),
                "i": e.inverse.to_json(),
                "cb": e.cursor_before,
                "ca": e.cursor_after,
                "eb": e.extra_before,
                "g": e.group,
            })
        };
        let keep = self.history.len().saturating_sub(UNDO_FILE_ENTRIES);
        let body = serde_json::json!({
            "version": 1,
            "hash": format!("{:016x}", rope_hash(&self.text)),
            "len": self.text.len_chars(),
            "group": self.group,
            "history": self.history[keep..].iter().map(entry).collect::<Vec<_>>(),
            "redo": self.redo_stack.iter().map(entry).collect::<Vec<_>>(),
        });
        write_atomically(&file, body.to_string().as_bytes());
    }

    /// Bring back the history `save_undo` wrote — only if the file on disk is
    /// the very text it was written for. Anything else (edited elsewhere, a
    /// checkout) and the history would replay onto the wrong text.
    fn load_undo(&mut self) {
        let Some(file) = self.path.as_deref().and_then(state_file("undo", "")) else {
            return;
        };
        let Ok(raw) = std::fs::read_to_string(&file) else {
            return;
        };
        let Ok(body) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return;
        };
        let len = self.text.len_chars();
        if body["hash"].as_str() != Some(format!("{:016x}", rope_hash(&self.text)).as_str())
            || body["len"].as_u64() != Some(len as u64)
        {
            return;
        }
        let entry = |v: &serde_json::Value| {
            Some(HistoryEntry {
                forward: Transaction::from_json(&v["f"])?,
                inverse: Transaction::from_json(&v["i"])?,
                cursor_before: v["cb"].as_u64()? as usize,
                cursor_after: v["ca"].as_u64()? as usize,
                // Absent in undo files written before extras were kept.
                extra_before: v["eb"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|c| Some(c.as_u64()? as usize))
                            .collect()
                    })
                    .unwrap_or_default(),
                group: v["g"].as_u64()? as usize,
            })
        };
        let list = |key: &str| -> Option<Vec<HistoryEntry>> {
            body[key].as_array()?.iter().map(entry).collect()
        };
        let (Some(history), Some(redo)) = (list("history"), list("redo")) else {
            return;
        };
        // Every entry has to fit the text the one before it leaves behind,
        // walking each stack from the top down. A single bad length anywhere
        // would otherwise panic ropey on the undo that reaches it.
        let chain_ok = |entries: &[HistoryEntry], undoing: bool| {
            let mut expect = len;
            for e in entries.iter().rev() {
                let (input, output) = if undoing {
                    (&e.inverse, &e.forward)
                } else {
                    (&e.forward, &e.inverse)
                };
                if input.input_len() != expect {
                    return false;
                }
                expect = output.input_len();
            }
            true
        };
        if !chain_ok(&history, true) || !chain_ok(&redo, false) {
            return;
        }
        let top = history
            .iter()
            .chain(&redo)
            .map(|e| e.group)
            .max()
            .unwrap_or(0);
        self.group = (body["group"].as_u64().unwrap_or(0) as usize).max(top + 1);
        self.history = history;
        self.redo_stack = redo;
    }

    // ---- swap files ---------------------------------------------------------

    /// Save the unsaved text aside, if it moved since the last time. True
    /// when something was written.
    pub fn write_swap(&mut self) -> bool {
        // `swap_found` means the file holds an earlier session's unsaved work
        // that has not been recovered or discarded yet. Writing over it would
        // destroy exactly what it exists to keep.
        if !crate::config::swap_files()
            || self.large
            || self.swap_found
            || !self.modified
            || self.revision == self.swap_revision
        {
            return false;
        }
        let Some(path) = self.path.clone() else {
            return false;
        };
        let Some(file) = state_file("swap", ".swp")(&path) else {
            return false;
        };
        let mut body = format!(
            "crow-swap\n{}\n",
            path.canonicalize().unwrap_or(path).display()
        );
        body.push_str(&self.text.to_string());
        write_atomically(&file, body.as_bytes());
        self.swap_revision = self.revision;
        true
    }

    /// The text a swap file holds for this buffer's file, if there is one.
    pub fn read_swap(&self) -> Option<String> {
        let path = self.path.as_deref()?;
        let raw = std::fs::read_to_string(state_file("swap", ".swp")(path)?).ok()?;
        let rest = raw.strip_prefix("crow-swap\n")?;
        let (named, text) = rest.split_once('\n')?;
        // Two paths can hash to one file name; the header says which file the
        // text belongs to, and text from another file must not be offered.
        let mine = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        (named == mine.to_string_lossy()).then(|| text.to_string())
    }

    pub fn remove_swap(&mut self) {
        if let Some(file) = self.path.as_deref().and_then(state_file("swap", ".swp")) {
            let _ = std::fs::remove_file(file);
        }
        self.swap_found = false;
        self.swap_revision = self.revision;
    }

    // ---- convenience edits -------------------------------------------------

    /// Insert `s` at every cursor, as one transaction.
    ///
    /// This is what makes multi-cursor typing work: insert mode calls this per
    /// keystroke and every cursor gets the text in a single history entry.
    pub fn insert_at_cursor(&mut self, s: &str) {
        if self.extra.is_empty() {
            let tx = Transaction::insert(&self.text, self.cursor, s);
            let new_cursor = self.cursor + s.chars().count();
            self.apply(tx, new_cursor);
            return;
        }

        let mut points: Vec<usize> = std::iter::once(self.cursor)
            .chain(self.extra.iter().map(|&(_, c)| c))
            .collect();
        points.sort_unstable();
        points.dedup();
        let tx = Transaction::change(
            &self.text,
            points.iter().map(|&p| (p, p, Some(s.to_string()))),
        );
        let new_cursor = tx.map_pos(self.cursor, false);
        self.apply(tx, new_cursor);
    }

    /// Insert snippet text at the cursor: the text without its syntax goes
    /// in, and the cursor moves to the first tab stop with its placeholder
    /// selected (and a cursor on each mirror of it). The other stops wait in
    /// `snippet` for `next_snippet_stop`; the last is `$0`, or the end.
    pub fn insert_snippet(&mut self, snippet: &str) {
        let (text, stops) = crate::lsp::parse_snippet(snippet);
        let base = self.cursor;
        self.insert_at_cursor(&text);
        let end = self.cursor;
        let mut numbers: Vec<u32> = stops.iter().map(|s| s.0).filter(|&n| n > 0).collect();
        numbers.sort_unstable();
        numbers.dedup();
        numbers.push(0);
        self.snippet = numbers
            .iter()
            .map(|&n| {
                let ranges: Vec<(usize, usize)> = stops
                    .iter()
                    .filter(|s| s.0 == n)
                    .map(|&(_, a, c)| (base + a, base + c))
                    .collect();
                if ranges.is_empty() {
                    vec![(end, end)]
                } else {
                    ranges
                }
            })
            .collect();
        self.next_snippet_stop();
    }

    /// Select the next snippet stop. False when there is none left.
    pub fn next_snippet_stop(&mut self) -> bool {
        if self.snippet.is_empty() {
            return false;
        }
        let mut ranges = self.snippet.remove(0);
        ranges.sort_unstable();
        let len = self.text.len_chars();
        (self.anchor, self.cursor) = (ranges[0].0.min(len), ranges[0].1.min(len));
        self.extra = ranges[1..].to_vec();
        self.placeholder = self.anchor != self.cursor;
        true
    }

    /// If the selections are a snippet placeholder, delete them, so what is
    /// typed next replaces it.
    pub fn take_placeholder(&mut self) {
        if !std::mem::take(&mut self.placeholder) || self.anchor == self.cursor {
            return;
        }
        let mut ranges: Vec<(usize, usize)> = std::iter::once((self.anchor, self.cursor))
            .chain(self.extra.iter().copied())
            .map(|(a, c)| (a.min(c), a.max(c)))
            .collect();
        ranges.sort_unstable();
        ranges.dedup();
        let tx = Transaction::change(&self.text, ranges.iter().map(|&(a, c)| (a, c, None)));
        let cursor = tx.map_pos(self.anchor.min(self.cursor), true);
        self.apply(tx, cursor);
        for (a, c) in &mut self.extra {
            *a = *c;
        }
    }

    /// Drop extra selections that duplicate the primary or each other.
    pub fn dedupe_cursors(&mut self) {
        let primary = (self.anchor, self.cursor);
        self.extra.retain(|&e| e != primary);
        self.extra.sort_unstable();
        self.extra.dedup();
    }

    pub fn delete_range(&mut self, from: usize, to: usize) {
        if from >= to {
            return;
        }
        let to = to.min(self.text.len_chars());
        let tx = Transaction::delete(&self.text, from, to);
        self.apply(tx, from);
    }
}

/// What the filesystem currently says about a file, or `None` if it is missing
/// or unwilling to say. Both of those collapse to "we do not know", and the
/// caller treats not-knowing as permission to write.
///
// ponytail: mtime only. Two writes inside one filesystem timestamp tick are
// invisible to this; add `metadata.len()` to the comparison if that ever bites.
fn disk_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// Whether a file's first line ending is `\r\n`. The first one decides, the
/// way every other editor does it: a file mixing the two is rare, and
/// whichever it started with is the convention it meant.
fn is_crlf(text: &Rope) -> bool {
    let mut prev = None;
    for c in text.chars() {
        if c == '\n' {
            return prev == Some('\r');
        }
        prev = Some(c);
    }
    false
}

/// Write `text` to `path` through a temp file in the same directory, synced
/// and then renamed over the original, so a full disk or a crash mid-write
/// leaves the old file intact instead of a truncated one. A symlink is
/// followed, so the link survives and its target gets the text, and the
/// original's permissions carry over to the replacement.
///
/// When the directory refuses a new file (writable file, read-only dir) the
/// write falls back to truncating in place — the only write possible there.
// ponytail: rename gives the file a new inode, so hard links to it and its
// owner (when someone else's file is being edited as root) don't carry over;
// fall back to in-place for those if it ever matters.
fn save_atomically(path: &Path, text: &Rope, crlf: bool) -> std::io::Result<()> {
    let write = |file: File| -> std::io::Result<File> {
        // `write_to` only `write_all`s its chunks, and a dropped BufWriter
        // discards its flush error — so a truncated write would report success.
        let mut out = BufWriter::new(file);
        if crlf {
            for chunk in text.chunks() {
                out.write_all(chunk.replace('\n', "\r\n").as_bytes())?;
            }
        } else {
            text.write_to(&mut out)?;
        }
        out.into_inner().map_err(|e| e.into_error())
    };
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    let tmp = target.with_file_name(format!(".{name}.crow{}~", std::process::id()));
    let Ok(file) = File::create(&tmp) else {
        return write(File::create(&target)?).map(drop);
    };
    let staged = (|| {
        write(file)?.sync_all()?;
        if let Ok(meta) = std::fs::metadata(&target) {
            std::fs::set_permissions(&tmp, meta.permissions())?;
        }
        std::fs::rename(&tmp, &target)
    })();
    if staged.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    staged
}

/// The same file spelled two ways — `notes.txt` vs `./notes.txt` vs an absolute
/// path. `Path` compares component-wise, so `:w` on the file already open would
/// otherwise look like a save-as onto an existing file and be refused.
fn same_file(current: Option<&Path>, target: &Path) -> bool {
    let Some(current) = current else {
        return false;
    };
    current == target
        || matches!(
            (current.canonicalize(), target.canonicalize()),
            (Ok(a), Ok(b)) if a == b
        )
}

/// FNV-1a over the rope's bytes: stable across runs and Rust versions,
/// which `DefaultHasher` does not promise, and that is all it is for.
fn rope_hash(text: &Rope) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for chunk in text.chunks() {
        for b in chunk.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

/// `state_dir/<kind>/<hash of the file's absolute path><ext>`, as a closure
/// so it reads the same at every call site.
fn state_file(kind: &'static str, ext: &'static str) -> impl Fn(&Path) -> Option<PathBuf> {
    move |path: &Path| {
        let abs = path
            .canonicalize()
            .ok()
            .or_else(|| std::env::current_dir().ok().map(|d| d.join(path)))?;
        let key = rope_hash(&Rope::from_str(&abs.to_string_lossy()));
        Some(
            crate::config::state_dir()
                .join(kind)
                .join(format!("{key:016x}{ext}")),
        )
    }
}

/// Write via a temp file and a rename, so a crash mid-write leaves the old
/// file rather than half a new one. Best effort: these files are a safety net,
/// and failing to write one must never interrupt an edit.
fn write_atomically(file: &Path, bytes: &[u8]) {
    let Some(dir) = file.parent() else {
        return;
    };
    let _ = std::fs::create_dir_all(dir);
    let tmp = file.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, bytes).is_ok() && std::fs::rename(&tmp, file).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(s: &str) -> Document {
        Document {
            text: Rope::from_str(s),
            ..Document::empty()
        }
    }

    #[test]
    fn editing_defers_the_reparse_until_it_is_settled() {
        let mut d = Document {
            path: Some("t.rs".into()),
            ..doc("")
        };
        d.insert_at_cursor("fn main() {}");
        // The edit only flagged the buffer; nothing has been parsed yet.
        assert!(d.syntax.is_none());
        d.settle_syntax();
        assert!(
            d.syntax.as_ref().is_some_and(|s| !s.spans.is_empty()),
            "settling colors the buffer"
        );
        // Settling again with no edit is a no-op, and keeps the colors.
        d.settle_syntax();
        assert!(d.syntax.as_ref().is_some_and(|s| !s.spans.is_empty()));
    }

    #[test]
    fn trailing_newline_does_not_add_a_line() {
        assert_eq!(doc("a\nb\n").line_count(), 2);
        assert_eq!(doc("a\nb").line_count(), 2);
        assert_eq!(doc("").line_count(), 1);
    }

    #[test]
    fn undo_groups_collapse_a_typing_burst() {
        let mut d = doc("");
        for c in "hello".chars() {
            d.insert_at_cursor(&c.to_string());
        }
        assert_eq!(d.text.to_string(), "hello");

        // One undo, because every keystroke shared a group.
        d.undo();
        assert_eq!(d.text.to_string(), "");
    }

    #[test]
    fn committing_starts_a_new_undo_group() {
        let mut d = doc("");
        d.insert_at_cursor("abc");
        d.commit_undo_group();
        d.insert_at_cursor("def");
        assert_eq!(d.text.to_string(), "abcdef");

        d.undo();
        assert_eq!(d.text.to_string(), "abc");
        d.undo();
        assert_eq!(d.text.to_string(), "");
    }

    #[test]
    fn redo_replays_a_whole_group() {
        let mut d = doc("");
        d.insert_at_cursor("abc");
        d.commit_undo_group();
        d.undo();
        assert_eq!(d.text.to_string(), "");
        d.redo();
        assert_eq!(d.text.to_string(), "abc");
    }

    #[test]
    fn editing_after_undo_clears_redo() {
        let mut d = doc("");
        d.insert_at_cursor("abc");
        d.commit_undo_group();
        d.undo();
        d.insert_at_cursor("xyz");
        assert!(!d.redo());
        assert_eq!(d.text.to_string(), "xyz");
    }

    #[test]
    fn undo_restores_cursor() {
        let mut d = doc("hello");
        d.cursor = 5;
        d.insert_at_cursor(" world");
        assert_eq!(d.cursor, 11);
        d.undo();
        assert_eq!(d.cursor, 5);
    }

    #[test]
    fn save_refuses_a_file_that_changed_underneath_us() {
        let path = std::env::temp_dir().join(format!("crow-mtime-test-{}", std::process::id()));
        std::fs::write(&path, "original\n").unwrap();

        // Unchanged file: the guard stays out of the way.
        let mut d = Document::open(&path).unwrap();
        d.insert_at_cursor("mine ");
        assert!(d.save(false).is_ok());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine original\n");

        // Somebody else writes it. Faking the stamp rather than sleeping keeps
        // the test off the filesystem's timestamp resolution.
        std::fs::write(&path, "theirs\n").unwrap();
        d.disk_mtime = Some(SystemTime::UNIX_EPOCH);
        d.insert_at_cursor("more ");
        assert!(d.save(false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs\n");
        assert!(d.modified, "a refused write must not look saved");

        // :w! goes through, and re-stamping means the next plain :w does too.
        assert!(d.save(true).is_ok());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "mine more original\n"
        );
        assert!(d.save(false).is_ok());

        // A buffer for a file that does not exist yet writes without a fight.
        let fresh = path.with_extension("new");
        let _ = std::fs::remove_file(&fresh);
        let mut n = Document::open(&fresh).unwrap();
        n.insert_at_cursor("hello");
        assert!(n.save(false).is_ok());

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&fresh);
    }

    #[test]
    fn a_large_file_opens_plain() {
        let dir = std::env::temp_dir().join(format!("crow-large-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.rs");
        let line = "fn f() { let x = 1; }\n";
        let copies = (crate::config::large_file_bytes() as usize).div_ceil(line.len());
        std::fs::write(&path, line.repeat(copies)).unwrap();
        let mut d = Document::open(&path).unwrap();
        assert!(d.large);
        d.settle_syntax();
        assert!(d.syntax.is_none(), "no tree-sitter for it");
        d.insert_at_cursor("x");
        assert!(!d.write_swap(), "and no swap file");

        std::fs::write(&path, line).unwrap();
        let mut small = Document::open(&path).unwrap();
        small.settle_syntax();
        assert!(!small.large && small.syntax.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn crlf_files_edit_as_lf_and_save_as_crlf() {
        let dir = std::env::temp_dir().join(format!("crow-crlf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("win.txt");
        std::fs::write(&path, "one\r\ntwo\r\n").unwrap();
        let mut d = Document::open(&path).unwrap();
        assert!(d.crlf);
        assert_eq!(d.text, "one\ntwo\n");
        assert_eq!(d.line_len(0), 3, "no \\r counted as a column");
        d.insert_at_cursor("x");
        d.save(false).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"xone\r\ntwo\r\n");

        // A plain file stays plain.
        std::fs::write(&path, "a\nb\r\n").unwrap();
        assert!(!Document::open(&path).unwrap().crlf);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_replaces_the_file_whole_and_keeps_its_mode_and_links() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("crow-atomic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.sh");
        let link = dir.join("link.sh");
        std::fs::write(&real, "old\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let mut d = Document::open(&link).unwrap();
        d.insert_at_cursor("new ");
        d.save(false).unwrap();
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new old\n");
        let mode = std::fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        let leftovers = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(leftovers, 2, "no temp file left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_refused_save_as_leaves_the_buffer_on_its_own_file() {
        let dir = std::env::temp_dir().join(format!("crow-saveas-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mine = dir.join("mine.txt");
        let theirs = dir.join("theirs.txt");
        std::fs::write(&mine, "mine\n").unwrap();
        std::fs::write(&theirs, "theirs\n").unwrap();

        let mut d = Document::open(&mine).unwrap();
        d.insert_at_cursor("edited ");

        // `:w theirs.txt` balks, and — the part that matters — does not drag
        // the buffer onto theirs.txt on the way out.
        assert!(d.save_as(&theirs, false).is_err());
        assert_eq!(d.path.as_deref(), Some(mine.as_path()));
        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "theirs\n");

        // So a plain `:w` still writes the file we were actually editing.
        assert!(d.save(false).is_ok());
        assert_eq!(std::fs::read_to_string(&mine).unwrap(), "edited mine\n");

        // The same file spelled differently is a save, not a save-as.
        assert!(d.save_as(dir.join(".").join("mine.txt"), false).is_ok());
        assert_eq!(d.path.as_deref(), Some(mine.as_path()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_save_as_preserves_the_original_buffer_and_recovery() {
        let dir = std::env::temp_dir().join(format!("crow-saveas-io-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mine = dir.join("mine.txt");
        std::fs::write(&mine, "mine\n").unwrap();
        let mut d = Document::open(&mine).unwrap();
        d.insert_at_cursor("edited ");
        // Seed a recovery file directly so this test is independent of the
        // user's swap-files option.
        let swap = state_file("swap", ".swp")(&mine).unwrap();
        let recovery = format!("crow-swap\n{}\nedited mine\n", mine.display());
        write_atomically(&swap, recovery.as_bytes());
        let stamp = d.disk_mtime;
        d.swap_revision = d.revision;

        // A missing parent fails while creating the destination; a directory
        // fails when renaming the staged file. Neither may retarget the buffer.
        for (target, force) in [
            (dir.join("missing").join("new.rs"), false),
            (dir.clone(), true),
        ] {
            assert!(d.save_as(target, force).is_err());
            assert_eq!(d.path.as_deref(), Some(mine.as_path()));
            assert_eq!(d.disk_mtime, stamp);
            assert_eq!(d.swap_revision, d.revision);
            assert!(d.modified);
            assert_eq!(std::fs::read_to_string(&swap).unwrap(), recovery);
        }
        d.save(false).unwrap();
        assert_eq!(std::fs::read_to_string(&mine).unwrap(), "edited mine\n");
        assert!(!swap.exists());

        // A successful save-as adopts the new file and permits later saves.
        let target = dir.join("new.rs");
        d.save_as(&target, false).unwrap();
        assert_eq!(d.path.as_deref(), Some(target.as_path()));
        assert!(!d.modified);
        d.insert_at_cursor("more ");
        d.save(false).unwrap();
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "edited more mine\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `replace_all` has to find the smallest middle that differs — the
    /// cursors outside it are the ones that stay put on a reload.
    #[test]
    fn replace_all_edits_only_the_stretch_that_differs() {
        let case = |before: &str, after: &str| {
            let mut d = doc(before);
            d.cursor = before.chars().count();
            d.anchor = d.cursor;
            let changed = d.replace_all(after);
            assert_eq!(d.text.to_string(), after, "{before:?} -> {after:?}");
            changed
        };
        assert!(case("one\ntwo\n", "one\nTWO\nthree\n"));
        assert!(case("", "new"));
        assert!(case("gone", ""));
        assert!(case("head tail", "head middle tail"));
        assert!(case("abab", "ab")); // the tail could be double-counted
        assert!(case("ab", "abab"));
        assert!(case("héllo wörld", "héllo wörld!")); // multi-byte chars
        assert!(!case("same\n", "same\n"), "no edit when they already agree");

        // The change covers the middle only: a cursor before it does not move.
        let mut d = doc("keep this: old\n");
        d.cursor = 4;
        d.anchor = 4;
        d.replace_all("keep this: new\n");
        assert_eq!(d.cursor, 4);
        assert_eq!(d.text.to_string(), "keep this: new\n");
        d.undo();
        assert_eq!(d.text.to_string(), "keep this: old\n");
    }

    #[test]
    fn normal_mode_cursor_stops_before_line_end() {
        let mut d = doc("abc\ndef");
        d.cursor = 3;
        d.clamp_cursor(false);
        assert_eq!(d.cursor, 2);

        d.cursor = 3;
        d.clamp_cursor(true);
        assert_eq!(d.cursor, 3);
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;

    fn doc(s: &str) -> Document {
        Document {
            text: Rope::from_str(s),
            ..Document::empty()
        }
    }

    /// Undo and redo move text just as edits do; a fold must ride along.
    #[test]
    fn undo_and_redo_keep_folds_on_their_lines() {
        let mut d = doc("a\nb\nc\nd\ne\nf\n");
        d.folds.push((d.line_start(3), d.line_start(4))); // d..e
        d.delete_range(0, 2); // drop "a"
        d.commit_undo_group();
        assert_eq!(d.fold_lines().collect::<Vec<_>>(), [(2, 3)]);
        d.undo();
        assert_eq!(d.fold_lines().collect::<Vec<_>>(), [(3, 4)]);
        d.redo();
        assert_eq!(d.fold_lines().collect::<Vec<_>>(), [(2, 3)]);
    }

    #[test]
    fn undo_back_to_the_saved_text_is_clean() {
        let mut d = doc("x");
        d.insert_at_cursor("y");
        d.commit_undo_group();
        assert!(d.modified);
        d.undo();
        assert!(!d.modified, "the text is what disk holds again");
        d.redo();
        assert!(d.modified);

        // Saved after the edit, then undone past it and edited: the saved
        // text can't be reached by undo or redo any more.
        d.mark_clean();
        d.undo();
        assert!(d.modified);
        d.insert_at_cursor("z");
        d.commit_undo_group();
        d.undo();
        assert!(d.modified, "\"{}\" is not what was saved", d.text);
    }

    #[test]
    fn disk_in_sync_notices_an_external_write() {
        let path = std::env::temp_dir().join(format!("crow-sync-test-{}", std::process::id()));
        std::fs::write(&path, "a\n").unwrap();
        let mut d = Document::open(&path).unwrap();
        assert!(d.disk_in_sync());
        // Someone else wrote it. Faking our stamp, as the save test does,
        // keeps this off the filesystem's timestamp resolution.
        d.disk_mtime = Some(SystemTime::UNIX_EPOCH);
        assert!(!d.disk_in_sync());
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    /// The whole point of the incremental path, as a number.
    ///
    /// Self-calibrating rather than an absolute millisecond budget, so it
    /// means the same thing on a slow machine: an edit plus colouring one
    /// screenful must cost a fraction of what re-parsing the file costs.
    /// Ignored by default — it is a benchmark, and it takes a second.
    #[test]
    #[ignore]
    fn editing_beats_reparsing_the_file() {
        let big: String = std::iter::repeat_n(include_str!("editor.rs"), 4).collect();
        let mut doc = Document {
            text: Rope::from_str(&big),
            path: Some(PathBuf::from("big.rs")),
            ..Document::empty()
        };
        doc.refresh_syntax();
        doc.cursor = doc.text.len_chars() / 2;
        eprintln!("{} lines, {} KB", doc.line_count(), big.len() / 1024);

        let start = std::time::Instant::now();
        for _ in 0..100 {
            doc.insert_at_cursor("x");
            let line = doc.cursor_line();
            doc.highlight_range(line, line + 40); // what a frame asks for
        }
        let edit = start.elapsed() / 100;

        let start = std::time::Instant::now();
        for _ in 0..10 {
            doc.insert_at_cursor("x");
            // `refresh_syntax` only marks the buffer stale; the reparse
            // itself is `settle_syntax`, and that is the cost to beat.
            doc.refresh_syntax();
            doc.settle_syntax();
        }
        let full = start.elapsed() / 10;

        eprintln!("edit {edit:?} vs full reparse {full:?}");
        assert!(
            edit * 10 < full,
            "incremental parsing lost its advantage: {edit:?} vs {full:?}"
        );
    }
}

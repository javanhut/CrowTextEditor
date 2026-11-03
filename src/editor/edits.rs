//! Finding a character on the line (`f` `t` `F` `T`, `A-.`), and the edits
//! that rewrite every selection where it stands: `r`, the case commands,
//! `>` / `<`, and moving lines with `Alt-Down` / `Alt-Up`.
//!
//! None of these run once per cursor through `dispatch_per_cursor`: each
//! builds one transaction over every selection, so a multi-cursor edit is a
//! single change with no cursor remapping in between.

use std::collections::BTreeSet;

use super::*;
use crate::config::tab_width;
use crate::position;
use crate::transaction::Transaction;
use unicode_segmentation::UnicodeSegmentation;

/// One selection as an edit sees it: the chars it covers, and how to put it
/// back afterwards — facing backward, or a bare caret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Span {
    pub from: usize,
    pub to: usize,
    pub backward: bool,
    pub caret: bool,
}

/// Which way `f`/`t`/`F`/`T` look, and whether they stop short of the char.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Find {
    pub forward: bool,
    pub till: bool,
}

/// Where the caret lands for the `count`'th `c` on `from`'s line, or `None`
/// when the line runs out first. With `again` (`A-.`), `t` and `T` pass over
/// a match right next to the caret, which is where the last one left it, so
/// repeating moves on instead of sticking.
fn find_target(
    t: ropey::RopeSlice,
    from: usize,
    find: Find,
    c: char,
    count: usize,
    again: bool,
) -> Option<usize> {
    if from >= t.len_chars() {
        return None;
    }
    let line = t.char_to_line(from);
    let start = t.line_to_char(line);
    let end = start + position::line_len_without_newline(t.line(line));
    let skip = if find.till && again { 2 } else { 1 };
    let hit = if find.forward {
        (from + skip..end)
            .filter(|&p| t.char(p) == c)
            .nth(count - 1)?
    } else {
        (start..from.checked_sub(skip - 1)?)
            .rev()
            .filter(|&p| t.char(p) == c)
            .nth(count - 1)?
    };
    Some(match (find.forward, find.till) {
        (_, false) => hit,
        (true, true) => hit - 1,
        (false, true) => hit + 1,
    })
}

impl Editor {
    /// `f` and friends: select from the caret to the character. In `v` the
    /// head moves there and the selection grows or shrinks as with any
    /// motion. A selection with no such character on its line stays put.
    pub(crate) fn find_char(&mut self, find: Find, c: char, count: usize, again: bool) {
        self.last_find = Some((find, c));
        let count = count.max(1);
        let extend = self.extend;
        if extend {
            self.motion_start();
        }
        let doc = self.doc_mut();
        let text = doc.text.clone();
        let t = text.slice(..);
        let mut found = false;
        let mut step = |(a, cur): (usize, usize)| -> (usize, usize) {
            if extend {
                // motion_start left (origin, head), both inclusive.
                return match find_target(t, cur, find, c, count, again) {
                    Some(h) => {
                        found = true;
                        (a, h)
                    }
                    None => (a, cur),
                };
            }
            let head = selections::head(t, (a, cur));
            match find_target(t, head, find, c, count, again) {
                Some(h) => {
                    found = true;
                    if find.forward {
                        (head, position::next_grapheme_boundary(t, h))
                    } else {
                        // Backward, the caret is the cursor and the anchor
                        // is half-open past the character it started on.
                        (position::next_grapheme_boundary(t, head), h)
                    }
                }
                None => (a, cur),
            }
        };
        (doc.anchor, doc.cursor) = step((doc.anchor, doc.cursor));
        for sel in &mut doc.extra {
            *sel = step(*sel);
        }
        doc.goal_col = None;
        doc.dedupe_cursors();
        if extend {
            self.motion_end();
        }
        self.keep_selection = true;
        if !found {
            self.set_status(format!("no {c:?} on this line"));
        }
    }

    /// `A-.`: the last `f`/`t`/`F`/`T` again, from where the caret is now.
    pub(crate) fn repeat_find(&mut self) {
        let count = self.take_count();
        match self.last_find {
            Some((find, c)) => self.find_char(find, c, count, true),
            None => {
                self.keep_selection = true;
                self.set_status("no previous f / t");
            }
        }
    }

    /// Every selection as an edit sees it, primary first: the range it
    /// covers, which is the character under a bare caret.
    pub(crate) fn selection_spans(&self) -> Vec<Span> {
        let doc = self.doc();
        let t = doc.text.slice(..);
        let len = doc.text.len_chars();
        std::iter::once((doc.anchor, doc.cursor))
            .chain(doc.extra.iter().copied())
            .map(|(a, c)| {
                let (a, c) = (a.min(len), c.min(len));
                if a == c {
                    Span {
                        from: c,
                        to: position::next_grapheme_boundary(t, c),
                        backward: false,
                        caret: true,
                    }
                } else {
                    Span {
                        from: position::grapheme_floor(t, a.min(c)),
                        to: position::grapheme_ceil(t, a.max(c)),
                        backward: a > c,
                        caret: false,
                    }
                }
            })
            .collect()
    }

    /// Replace each span's range with the string at the same index, as one
    /// transaction; an empty span is an insertion. Spans that overlap one
    /// already taken are left alone. Afterwards each selection covers its
    /// new text, facing the way it did, and a caret stays a caret.
    pub(crate) fn replace_spans(&mut self, spans: &[Span], new: &[String]) {
        self.keep_selection = true;
        let doc = self.doc();
        let mut order: Vec<usize> = (0..spans.len()).collect();
        order.sort_by_key(|&i| (spans[i].from, spans[i].to));
        let mut changes = Vec::new();
        let mut taken: Option<(usize, usize)> = None;
        for i in order {
            let Span { from, to, .. } = spans[i];
            if let Some((f, t)) = taken {
                if (f, t) == (from, to) || from < t {
                    continue; // the same range again, or overlapping one
                }
            }
            taken = Some((from, to));
            if doc.text.slice(from..to) != new[i].as_str() {
                changes.push((from, to, Some(new[i].clone())));
            }
        }
        if changes.is_empty() {
            return;
        }
        let tx = Transaction::change(&doc.text, changes);
        let mapped: Vec<(usize, usize)> = spans
            .iter()
            .map(|span| {
                let s = tx.map_pos(span.from, true);
                let e = tx.map_pos(span.to, false);
                match (span.caret, span.backward) {
                    (true, _) => (s, s),
                    (false, true) => (e, s),
                    (false, false) => (s, e),
                }
            })
            .collect();
        let doc = self.doc_mut();
        doc.apply(tx, mapped[0].1);
        (doc.anchor, doc.cursor) = mapped[0];
        doc.extra = mapped[1..].to_vec();
        doc.dedupe_cursors();
    }

    /// Replace the text of every selection — or the character under a bare
    /// caret — with `f` of it, as one transaction.
    pub(crate) fn rewrite_selections(&mut self, f: impl Fn(&str) -> String) {
        let spans = self.selection_spans();
        let text = &self.doc().text;
        let new: Vec<String> = spans
            .iter()
            .map(|s| f(&text.slice(s.from..s.to).to_string()))
            .collect();
        self.replace_spans(&spans, &new);
    }

    /// The lines any selection touches, in order. A selection ending at a
    /// line start doesn't touch that line.
    pub(crate) fn touched_lines(&self) -> BTreeSet<usize> {
        let doc = self.doc();
        let len = doc.text.len_chars();
        let last_line = doc.line_count().saturating_sub(1);
        let mut lines = BTreeSet::new();
        for (a, c) in std::iter::once((doc.anchor, doc.cursor)).chain(doc.extra.iter().copied()) {
            let (s, e) = (a.min(c).min(len), a.max(c).min(len));
            let first = doc.text.char_to_line(s).min(last_line);
            let last = if e > s {
                doc.text.char_to_line(e - 1).min(last_line)
            } else {
                first
            };
            lines.extend(first..=last);
        }
        lines
    }

    /// `r`: every selected character becomes `c`. Line breaks stay, so a
    /// selection across lines keeps its shape.
    pub(crate) fn replace_chars(&mut self, c: char) {
        let with = c.to_string();
        self.rewrite_selections(|s| {
            s.graphemes(true)
                .map(|g| if g == "\n" || g == "\r\n" { g } else { &with })
                .collect()
        });
    }

    /// `>` and `<`: shift every line a selection touches by `count` levels.
    /// Indenting skips empty lines; outdenting takes off what is there, up
    /// to `count` levels of it.
    pub(crate) fn shift_lines(&mut self, indent: bool) {
        let count = self.take_count();
        self.keep_selection = true;
        let lines = self.touched_lines();
        let doc = self.doc();
        let len = doc.text.len_chars();
        let sels: Vec<(usize, usize)> = std::iter::once((doc.anchor, doc.cursor))
            .chain(doc.extra.iter().copied())
            .map(|(a, c)| (a.min(len), c.min(len)))
            .collect();
        let Some(&first) = lines.first() else {
            return;
        };
        let unit = indent_unit_near(doc, first);
        let width = if unit == "\t" {
            tab_width()
        } else {
            unit.chars().count()
        }
        .max(1);
        let mut changes = Vec::new();
        for line in lines {
            let start = doc.line_start(line);
            let line_len = doc.line_len(line);
            if indent {
                if line_len > 0 {
                    changes.push((start, start, Some(unit.repeat(count))));
                }
                continue;
            }
            let text = doc.line(line);
            let (mut i, mut levels) = (0, 0);
            while levels < count && i < line_len {
                match text.char(i) {
                    '\t' => i += 1,
                    ' ' => {
                        let run = i;
                        while i < line_len && i - run < width && text.char(i) == ' ' {
                            i += 1;
                        }
                    }
                    _ => break,
                }
                levels += 1;
            }
            if i > 0 {
                changes.push((start, start + i, None));
            }
        }
        if changes.is_empty() {
            return;
        }
        let tx = Transaction::change(&doc.text, changes);
        // A selection of whole lines keeps its line starts, so it still
        // covers the indent it just got; a caret or a part of a line rides
        // along with its text.
        let mapped: Vec<(usize, usize)> = sels
            .iter()
            .map(|&(a, c)| {
                let (s, e) = (a.min(c), a.max(c));
                let at_line_start = |p: usize| p == doc.line_start(doc.text.char_to_line(p));
                let whole = s < e && at_line_start(s) && (e == len || at_line_start(e));
                (tx.map_pos(a, whole), tx.map_pos(c, whole))
            })
            .collect();
        let doc = self.doc_mut();
        doc.apply(tx, mapped[0].1);
        (doc.anchor, doc.cursor) = mapped[0];
        doc.extra = mapped[1..].to_vec();
        doc.goal_col = None;
        doc.dedupe_cursors();
    }
}

impl Editor {
    /// `Alt-Down` / `Alt-Up`: move the lines the selections touch down or up past
    /// their neighbour, `count` times. Each run of adjacent lines moves as a
    /// block, the selections ride along, and nothing moves once a block
    /// would leave the buffer.
    pub(crate) fn move_lines(&mut self, down: bool) {
        let count = self.take_count();
        self.keep_selection = true;
        for _ in 0..count {
            if !self.move_lines_once(down) {
                let edge = if down { "bottom" } else { "top" };
                self.set_status(format!("already at the {edge}"));
                break;
            }
        }
        self.doc_mut().goal_col = None;
    }

    fn move_lines_once(&mut self, down: bool) -> bool {
        let lines = self.touched_lines();
        let doc = self.doc();
        let line_count = doc.line_count();
        // Runs of adjacent lines, as (first, last).
        let mut blocks: Vec<(usize, usize)> = Vec::new();
        for line in lines {
            match blocks.last_mut() {
                Some((_, last)) if *last + 1 == line => *last = line,
                _ => blocks.push((line, line)),
            }
        }
        let (Some(&(top, _)), Some(&(_, bottom))) = (blocks.first(), blocks.last()) else {
            return false;
        };
        if (down && bottom + 1 >= line_count) || (!down && top == 0) {
            return false;
        }
        let content = |l: usize| {
            doc.text
                .slice(doc.line_start(l)..doc.line_end(l))
                .to_string()
        };
        let joined = |a: usize, b: usize| (a..=b).map(content).collect::<Vec<_>>().join("\n");

        // Each block swaps places with the line past it. The region is the
        // block and that line, without the last one's line break, so the
        // buffer's final newline (or its absence) never moves. Positions
        // map by hand: inside a replaced region `map_pos` can only collapse.
        let mut changes = Vec::new();
        // (from, to, shift): positions in from..=to move by shift.
        let mut moves: Vec<(usize, usize, isize)> = Vec::new();
        for &(a, b) in &blocks {
            let (bs, be) = (doc.line_start(a), doc.line_end(b));
            if down {
                let other = b + 1;
                let (os, oe) = (doc.line_start(other), doc.line_end(other));
                changes.push((
                    bs,
                    oe,
                    Some(format!("{}\n{}", content(other), joined(a, b))),
                ));
                // The block, up to and including where the line past it
                // starts: a whole-line selection ends there.
                moves.push((bs, os, (oe - os + 1) as isize));
                moves.push((os + 1, oe, -((os - bs) as isize)));
            } else {
                let other = a - 1;
                let os = doc.line_start(other);
                changes.push((
                    os,
                    be,
                    Some(format!("{}\n{}", joined(a, b), content(other))),
                ));
                moves.push((bs, be + 1, -((bs - os) as isize)));
                moves.push((os, bs - 1, (be - bs + 1) as isize));
            }
        }
        let len = doc.text.len_chars();
        let map = |p: usize| -> usize {
            let shift = moves
                .iter()
                .find(|&&(from, to, _)| (from..=to).contains(&p))
                .map_or(0, |m| m.2);
            (p as isize + shift).clamp(0, len as isize) as usize
        };
        let at_line_start = |p: usize| p == doc.line_start(doc.text.char_to_line(p));
        let sels: Vec<(usize, usize)> = std::iter::once((doc.anchor, doc.cursor))
            .chain(doc.extra.iter().copied())
            .map(|(a, c)| (a.min(len), c.min(len)))
            .collect();
        // Whole lines ending at the end of a buffer with no final newline:
        // moved up, the end lands on the line break it now has after it,
        // and has to step over it to stay whole lines.
        let whole_at_eof: Vec<bool> = sels
            .iter()
            .map(|&(a, c)| a != c && a.max(c) == len && at_line_start(a.min(c)))
            .collect();
        let mapped: Vec<(usize, usize)> = sels.iter().map(|&(a, c)| (map(a), map(c))).collect();
        let tx = Transaction::change(&doc.text, changes);
        let doc = self.doc_mut();
        doc.apply(tx, mapped[0].1);
        let mapped: Vec<(usize, usize)> = mapped
            .into_iter()
            .zip(whole_at_eof)
            .map(|((a, c), whole)| {
                let step = |p: usize| {
                    let over = whole && p < len && doc.text.char(p) == '\n';
                    p + usize::from(over)
                };
                if a > c {
                    (step(a), c)
                } else {
                    (a, step(c))
                }
            })
            .collect();
        (doc.anchor, doc.cursor) = mapped[0];
        doc.extra = mapped[1..].to_vec();
        true
    }
}

impl Editor {
    /// `C-r` then a register, in insert mode: its text goes in at every
    /// cursor as a paste does — verbatim, no auto-indent or autoclose. `"`
    /// is the unnamed register, the one `d`/`c`/`y` fill without a name.
    pub(crate) fn insert_register(&mut self, name: char) {
        let text = if name == '"' {
            Some(self.register.clone())
        } else {
            self.registers.get(&name).cloned()
        };
        let Some(text) = text.filter(|t| !t.is_empty()) else {
            self.set_status(format!("register {name} is empty"));
            return;
        };
        // `.` and macros get the text, not `C-r a`: replaying the keys
        // would insert whatever the register holds by then.
        self.unrecord_last();
        self.unrecord_last();
        self.record_effect(Input::Paste(text.clone()));
        self.handle_paste_inner(&text);
    }
}

/// One level of indentation as this part of the file writes it: the
/// `.editorconfig` style if there is one, else that of the nearest indented
/// line, else spaces.
fn indent_unit_near(doc: &Document, line: usize) -> String {
    const LOOK: usize = 500;
    let lines = doc.line_count();
    let near = (line.saturating_sub(LOOK)..=line)
        .rev()
        .chain(line + 1..lines.min(line + LOOK));
    let style = near
        .filter(|&l| l < lines && doc.line_len(l) > 0)
        .map(|l| doc.line(l).char(0))
        .find(|c| *c == ' ' || *c == '\t')
        .map_or(String::new(), String::from);
    crate::commands::indent_unit(doc, &style)
}

#[cfg(test)]
mod tests {
    use crate::editor::tests::{editor_with, press};

    fn text(editor: &crate::editor::Editor) -> String {
        editor.doc().text.to_string()
    }

    fn selected(editor: &crate::editor::Editor) -> String {
        let doc = editor.doc();
        let (a, c) = (doc.anchor, doc.cursor);
        doc.text.slice(a.min(c)..a.max(c)).to_string()
    }

    #[test]
    fn f_and_t_select_to_the_character_on_the_line() {
        let mut editor = editor_with("let a = f(x, y), z;\nnext,");
        press(&mut editor, "f ,");
        assert_eq!(selected(&editor), "let a = f(x,");
        press(&mut editor, "d");
        assert_eq!(text(&editor), " y), z;\nnext,");

        let mut editor = editor_with("a, b, c, d");
        press(&mut editor, "t ,");
        assert_eq!(selected(&editor), "a");
        press(&mut editor, "t ,");
        assert_eq!(selected(&editor), "a", "t again stays put…");
        press(&mut editor, "A-.");
        assert_eq!(selected(&editor), "a, b", "…but A-. moves on");
        press(&mut editor, "2f ,");
        assert_eq!(selected(&editor), "b, c,");
    }

    #[test]
    fn f_stops_at_the_end_of_the_line() {
        let mut editor = editor_with("abc\nx,y");
        press(&mut editor, "f ,");
        assert_eq!(editor.doc().cursor, 0, "nothing on this line: no move");
        assert!(editor.status.contains("no ','"));
    }

    #[test]
    fn backward_finds_and_repeat() {
        let mut editor = editor_with("one(two(three))");
        press(&mut editor, "$");
        press(&mut editor, "F (");
        assert_eq!(selected(&editor), "(three))", "from the caret's own char");
        press(&mut editor, "A-.");
        assert_eq!(selected(&editor), "(two(");
        press(&mut editor, "$ T (");
        assert_eq!(selected(&editor), "three))");
    }

    #[test]
    fn find_extends_in_select_mode_and_runs_at_every_cursor() {
        let mut editor = editor_with("ab-cd-ef");
        press(&mut editor, "v f - f -");
        assert_eq!(selected(&editor), "ab-cd-");

        let mut editor = editor_with("x = 1;\ny = 22;\n");
        press(&mut editor, "C f ; d");
        assert_eq!(text(&editor), "\n\n");
    }

    #[test]
    fn dot_repeats_a_find_with_its_edit() {
        let mut editor = editor_with("a,b,c,d");
        press(&mut editor, "t , d");
        assert_eq!(text(&editor), ",b,c,d");
        press(&mut editor, "l .");
        assert_eq!(text(&editor), ",,c,d");
    }

    #[test]
    fn r_replaces_every_selected_character_but_line_breaks() {
        let mut editor = editor_with("hello\nworld");
        press(&mut editor, "r x");
        assert_eq!(text(&editor), "xello\nworld");
        press(&mut editor, "ga r -");
        assert_eq!(text(&editor), "-----\n-----");
        press(&mut editor, "u");
        assert_eq!(text(&editor), "xello\nworld", "one undo step");
    }

    #[test]
    fn case_commands_rewrite_each_selection() {
        let mut editor = editor_with("Hello World");
        press(&mut editor, "~");
        assert_eq!(text(&editor), "hello World");
        assert_eq!(editor.doc().cursor, 0, "a caret stays put");
        press(&mut editor, "ga A-`");
        assert_eq!(text(&editor), "HELLO WORLD");
        assert_eq!(selected(&editor), "HELLO WORLD", "the selection survives");
        press(&mut editor, "`");
        assert_eq!(text(&editor), "hello world");

        // Length-changing case maps keep every cursor on its own text.
        let mut editor = editor_with("straße\nab");
        press(&mut editor, "C e A-`");
        assert_eq!(text(&editor), "STRASSE\nAB");
        let doc = editor.doc();
        let mut sels: Vec<String> = editor
            .selections()
            .iter()
            .map(|&(s, e)| doc.text.slice(s..e).to_string())
            .collect();
        sels.sort();
        assert_eq!(sels, ["AB", "STRASSE"]);
    }

    #[test]
    fn indent_and_dedent_lines() {
        let mut editor = editor_with("fn a() {\nx\n\ny\n}");
        press(&mut editor, "j V j j >");
        assert_eq!(text(&editor), "fn a() {\n    x\n\n    y\n}");
        assert_eq!(
            selected(&editor),
            "    x\n\n    y\n",
            "still the whole lines"
        );
        press(&mut editor, "<");
        assert_eq!(text(&editor), "fn a() {\nx\n\ny\n}");

        let mut editor = editor_with("\tz\nq");
        press(&mut editor, "j 2>");
        assert_eq!(
            text(&editor),
            "\tz\n\t\tq",
            "a tabbed file indents with tabs"
        );
        press(&mut editor, "3<");
        assert_eq!(text(&editor), "\tz\nq");

        let mut editor = editor_with("      a");
        press(&mut editor, "<");
        assert_eq!(text(&editor), "  a", "one level of spaces");
        press(&mut editor, "< <");
        assert_eq!(text(&editor), "a", "then what is left");
    }

    #[test]
    fn long_words_run_to_whitespace() {
        let mut editor = editor_with("foo.bar(x) next");
        press(&mut editor, "w");
        assert_eq!(selected(&editor), "foo");
        press(&mut editor, "0 W");
        assert_eq!(selected(&editor), "foo.bar(x) ");
        press(&mut editor, "0 E");
        assert_eq!(selected(&editor), "foo.bar(x)");
        press(&mut editor, "$ B");
        assert_eq!(selected(&editor), "next");
    }

    #[test]
    fn star_searches_the_whole_word_under_the_caret() {
        let mut editor = editor_with("foo bar foobar foo");
        press(&mut editor, "*");
        assert_eq!(editor.last_search, r"\bfoo\b");
        let doc = editor.doc();
        assert_eq!((doc.anchor, doc.cursor), (15, 18), "skips foobar");
        press(&mut editor, "n");
        assert_eq!(editor.doc().anchor, 0, "and n wraps round");

        // A selection is searched for literally.
        let mut editor = editor_with("a.b ab a.b");
        press(&mut editor, "E *");
        assert_eq!(editor.doc().anchor, 7);
    }

    #[test]
    fn flip_swaps_the_ends_of_every_selection() {
        let mut editor = editor_with("abc def");
        press(&mut editor, "w A-;");
        let doc = editor.doc();
        assert_eq!((doc.anchor, doc.cursor), (4, 0));
        assert_eq!(selected(&editor), "abc ");
    }

    #[test]
    fn moving_lines_carries_the_cursor_and_selection() {
        let mut editor = editor_with("one\ntwo\nthree\n");
        press(&mut editor, "l A-<down>");
        assert_eq!(text(&editor), "two\none\nthree\n");
        assert_eq!(editor.doc().cursor_line_col(), (1, 1), "still on the 'n'");
        press(&mut editor, "A-<down>");
        assert_eq!(
            text(&editor),
            "two\nthree\none\n",
            "the final newline stays put"
        );
        press(&mut editor, "A-<down>");
        assert_eq!(text(&editor), "two\nthree\none\n");
        assert!(editor.status.contains("bottom"));
        press(&mut editor, "2 A-<up>");
        assert_eq!(text(&editor), "one\ntwo\nthree\n");
        press(&mut editor, "u");
        assert_eq!(
            text(&editor),
            "two\nthree\none\n",
            "a count is one undo step"
        );

        // A block of whole lines moves as one, still selected; no newline
        // at the end of the buffer is no problem either.
        let mut editor = editor_with("a\nb\nc\nd");
        press(&mut editor, "V j A-<down>");
        assert_eq!(text(&editor), "c\na\nb\nd");
        assert_eq!(selected(&editor), "a\nb\n");
        press(&mut editor, "A-<down>");
        assert_eq!(text(&editor), "c\nd\na\nb");
        assert_eq!(selected(&editor), "a\nb");
        press(&mut editor, "A-<up> A-<up>");
        assert_eq!(text(&editor), "a\nb\nc\nd");
        assert_eq!(selected(&editor), "a\nb\n");
    }

    #[test]
    fn moving_lines_at_every_cursor() {
        let mut editor = editor_with("1\nx\n2\ny\n3");
        press(&mut editor, "ga s [xy] <enter>");
        assert_eq!(editor.selections().len(), 2);
        press(&mut editor, "A-<up>");
        assert_eq!(text(&editor), "x\n1\ny\n2\n3");
        let doc = editor.doc();
        let mut on: Vec<String> = editor
            .selections()
            .iter()
            .map(|&(s, e)| doc.text.slice(s..e).to_string())
            .collect();
        on.sort();
        assert_eq!(on, ["x", "y"], "each selection rode along");
        // Adjacent cursors are one block.
        let mut editor = editor_with("a\nb\nc");
        press(&mut editor, "j C A-<up>");
        assert_eq!(text(&editor), "b\nc\na");
    }

    #[test]
    fn insert_c_w_deletes_a_word_and_joins_at_the_line_start() {
        let mut editor = editor_with("x\nfoo.bar  baz");
        press(&mut editor, "j A C-w");
        assert_eq!(text(&editor), "x\nfoo.bar  ");
        press(&mut editor, "C-w");
        assert_eq!(text(&editor), "x\nfoo.");
        press(&mut editor, "C-w C-w");
        assert_eq!(text(&editor), "x\n");
        press(&mut editor, "C-w");
        assert_eq!(text(&editor), "x", "joined with the line above");
        press(&mut editor, "<esc> u");
        assert_eq!(
            text(&editor),
            "x\nfoo.bar  baz",
            "the insert is one undo step"
        );

        let mut editor = editor_with("a foo\nb bar");
        press(&mut editor, "C A C-w");
        assert_eq!(text(&editor), "a \nb ", "at every cursor");
    }

    #[test]
    fn insert_c_u_deletes_to_the_indent_then_the_line_start() {
        let mut editor = editor_with("a\n    foo bar");
        press(&mut editor, "j A C-u");
        assert_eq!(text(&editor), "a\n    ");
        press(&mut editor, "C-u");
        assert_eq!(text(&editor), "a\n");
        press(&mut editor, "C-u");
        assert_eq!(text(&editor), "a");
    }

    #[test]
    fn insert_c_r_pastes_a_register_and_dot_repeats_the_text() {
        let mut editor = editor_with("word");
        press(&mut editor, "w \" a y");
        press(&mut editor, "A C-r a");
        assert_eq!(text(&editor), "wordword");
        assert_eq!(editor.mode, crate::editor::Mode::Insert);
        press(&mut editor, "C-r \"");
        assert!(
            editor.status.contains("empty"),
            "nothing copied unnamed yet"
        );
        press(&mut editor, "<esc>");
        // The register changing doesn't change what `.` inserts.
        editor.registers.insert('a', "zzz".into());
        press(&mut editor, ".");
        assert_eq!(text(&editor), "wordwordword");
    }

    #[test]
    fn indent_keeps_the_caret_on_its_character() {
        let mut editor = editor_with("abc");
        press(&mut editor, "l l >");
        assert_eq!(text(&editor), "    abc");
        assert_eq!(editor.doc().cursor, 6);
        press(&mut editor, ".");
        assert_eq!(text(&editor), "        abc");
    }
}

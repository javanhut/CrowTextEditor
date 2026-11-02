//! Finding a character on the line (`f` `t` `F` `T`, `A-.`), and the edits
//! that rewrite every selection where it stands: `r`, the case commands, and
//! `>` / `<`.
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

    /// Replace the text of every selection — or the character under a bare
    /// caret — with `f` of it, as one transaction. Afterwards each selection
    /// covers its new text, facing the way it did; a caret stays a caret.
    pub(crate) fn rewrite_selections(&mut self, f: impl Fn(&str) -> String) {
        self.keep_selection = true;
        let doc = self.doc();
        let t = doc.text.slice(..);
        let len = doc.text.len_chars();
        // (from, to, backward, caret) per selection, primary first.
        let sels: Vec<(usize, usize, bool, bool)> = std::iter::once((doc.anchor, doc.cursor))
            .chain(doc.extra.iter().copied())
            .map(|(a, c)| {
                let (a, c) = (a.min(len), c.min(len));
                if a == c {
                    (c, position::next_grapheme_boundary(t, c), false, true)
                } else {
                    (
                        position::grapheme_floor(t, a.min(c)),
                        position::grapheme_ceil(t, a.max(c)),
                        a > c,
                        false,
                    )
                }
            })
            .collect();
        let mut order: Vec<(usize, usize)> = sels.iter().map(|s| (s.0, s.1)).collect();
        order.sort_unstable();
        order.dedup();
        let mut changes = Vec::new();
        let mut last = 0;
        for (from, to) in order {
            if from < last || from == to {
                continue; // overlapping another selection, or nothing there
            }
            let old = t.slice(from..to).to_string();
            let new = f(&old);
            if new != old {
                changes.push((from, to, Some(new)));
            }
            last = to;
        }
        if changes.is_empty() {
            return;
        }
        let tx = Transaction::change(&doc.text, changes);
        let mapped: Vec<(usize, usize)> = sels
            .iter()
            .map(|&(from, to, backward, caret)| {
                let s = tx.map_pos(from, true);
                let e = tx.map_pos(to, false);
                match (caret, backward) {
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
        let doc = self.doc();
        let len = doc.text.len_chars();
        let sels: Vec<(usize, usize)> = std::iter::once((doc.anchor, doc.cursor))
            .chain(doc.extra.iter().copied())
            .map(|(a, c)| (a.min(len), c.min(len)))
            .collect();
        let mut lines = BTreeSet::new();
        for &(a, c) in &sels {
            let (s, e) = (a.min(c), a.max(c));
            let first = doc.text.char_to_line(s);
            let last = if e > s {
                doc.text.char_to_line(e - 1)
            } else {
                first
            };
            lines.extend(first..=last);
        }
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
    fn indent_keeps_the_caret_on_its_character() {
        let mut editor = editor_with("abc");
        press(&mut editor, "l l >");
        assert_eq!(text(&editor), "    abc");
        assert_eq!(editor.doc().cursor, 6);
        press(&mut editor, ".");
        assert_eq!(text(&editor), "        abc");
    }
}

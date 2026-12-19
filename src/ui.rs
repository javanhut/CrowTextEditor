//! Drawing the editor.
//!
//! The whole screen is redrawn each frame. That is fast enough at terminal
//! sizes and avoids a class of stale-cell bugs; a damage-tracking renderer is
//! an optimisation to make later, once there is something to measure.

use std::io::Write;

use crossterm::style::{
    Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
};
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use crossterm::{cursor, queue};
use ropey::RopeSlice;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::config::tab_width;
use crate::editor::{Editor, Mode};
use crate::position::{self};

/// Take the mouse, or give it back to the terminal — `mouse` in crow.toml,
/// applied at startup and again on `:config!`.
pub fn set_mouse_capture(on: bool) {
    use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
    let mut out = std::io::stdout();
    let _ = if on {
        crossterm::execute!(out, EnableMouseCapture)
    } else {
        crossterm::execute!(out, DisableMouseCapture)
    };
}

pub fn render(editor: &Editor, out: &mut impl Write) -> std::io::Result<()> {
    // Synchronized updates make the terminal present the frame atomically
    // instead of painting it cell by cell as the bytes stream in; ignored by
    // terminals that don't support it.
    queue!(
        out,
        BeginSynchronizedUpdate,
        cursor::Hide,
        cursor::MoveTo(0, 0)
    )?;

    render_tree(editor, out)?;
    render_text(editor, out)?;
    // Each window drew with its own buffer's tab width; the rest of the
    // frame is about the focused one.
    editor.use_buffer_settings();
    render_splash(editor, out)?;
    render_status_line(editor, out)?;
    render_command_line(editor, out)?;
    render_prompt_popup(editor, out)?;
    render_tree_prompt(editor, out)?;
    render_picker(editor, out)?;
    render_completion(editor, out)?;
    render_hover(editor, out)?;
    render_signature(editor, out)?;
    render_pending_keys(editor, out)?;
    render_help(editor, out)?;

    match editor.screen_cursor() {
        Some((col, row)) => queue!(out, cursor::MoveTo(col, row), cursor::Show)?,
        None => queue!(out, cursor::Hide)?,
    }

    // The cursor shape is the clearest signal of which mode you're in. Some
    // terminals visibly blink the cursor every time the style is set, so only
    // send it when it actually changed.
    let insert = matches!(editor.mode, Mode::Insert | Mode::Terminal);
    let style = if insert {
        cursor::SetCursorStyle::SteadyBar
    } else {
        cursor::SetCursorStyle::SteadyBlock
    };
    LAST_CURSOR_INSERT.with(|last| {
        if last.get() != Some(insert) {
            last.set(Some(insert));
            let _ = queue!(out, style);
        }
    });

    queue!(out, EndSynchronizedUpdate)?;
    out.flush()
}

thread_local! {
    /// Whether the last cursor style we sent was the insert-mode bar.
    static LAST_CURSOR_INSERT: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

/// Cell styling: an overlay (selection or extra cursor) plus a syntax color.
/// (The primary cursor is the terminal's own.)
const ST_NONE: u8 = 0;
const ST_SEL: u8 = 1;
const ST_CURSOR: u8 = 2;
const ST_TRAIL: u8 = 3;

/// (overlay, color, BOLD/ITALIC flags) for one cell.
type Style = (u8, Option<Color>, u8);

fn render_text(editor: &Editor, out: &mut impl Write) -> std::io::Result<()> {
    let (wins, seps) = editor.window_rects();
    for &(id, rect) in &wins {
        if editor.show_splash() {
            // The splash owns the whole area: no gutter, no `~` rows.
            let (x, y, w, h) = rect;
            let theme = crate::theme::current();
            queue!(out, SetBackgroundColor(theme.bg.unwrap_or(Color::Reset)))?;
            for row in y..y + h {
                queue!(out, cursor::MoveTo(x, row), Print(" ".repeat(w as usize)))?;
            }
            queue!(out, ResetColor)?;
        } else if editor.preview_win() == Some(id) {
            render_preview(editor, rect, out)?;
        } else if editor.terminal_win() == Some(id) {
            render_terminal(editor, rect, out)?;
        } else {
            render_window(editor, id, rect, out)?;
        }
    }
    for &((x, y, w, h), vertical) in &seps {
        let theme = crate::theme::current();
        queue!(
            out,
            SetBackgroundColor(theme.bg.unwrap_or(Color::Reset)),
            SetForegroundColor(theme.gutter)
        )?;
        if vertical {
            for row in y..y + h {
                queue!(out, cursor::MoveTo(x, row), Print("│"))?;
            }
        } else {
            queue!(out, cursor::MoveTo(x, y), Print("─".repeat(w as usize)))?;
        }
        queue!(out, ResetColor)?;
    }
    Ok(())
}

fn render_window(
    editor: &Editor,
    id: usize,
    rect: crate::editor::Rect,
    out: &mut impl Write,
) -> std::io::Result<()> {
    let (rx, ry, rw, rh) = rect;
    if rw == 0 || rh == 0 {
        return Ok(());
    }

    let focused = id == editor.focused;
    // NO_COLOR suppresses background colors too. Selection still needs a
    // visible non-color attribute so the next delete is reviewable.
    let monochrome = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
    let win = editor.layout.find(id).expect("window exists");
    let own_doc = if focused {
        editor.doc()
    } else {
        &editor.documents[win.doc.min(editor.documents.len() - 1)]
    };
    crate::config::set_buffer_tab_width(own_doc.editorconfig.width());
    // The focused window's live state is in its document; other windows render
    // from their stashed state.
    let (doc, cursor, anchor, extra, view_line, view_row, view_col) = if focused {
        let d = editor.doc();
        (
            d,
            d.cursor,
            d.anchor,
            d.extra.clone(),
            d.view_line,
            d.view_row,
            d.view_col,
        )
    } else {
        let d = &editor.documents[win.doc.min(editor.documents.len() - 1)];
        (
            d,
            win.cursor,
            win.anchor,
            win.extra.clone(),
            win.view_line,
            win.view_row,
            win.view_col,
        )
    };

    let diags: &[crate::lsp::Diagnostic] = doc
        .path
        .as_ref()
        .and_then(|p| p.canonicalize().ok())
        .and_then(|p| editor.diagnostics.get(&p))
        .map(|v| v.as_slice())
        .unwrap_or(&[]);

    let len = doc.text.len_chars();
    let line_count = doc.line_count();
    let gutter = doc.line_count().to_string().len().max(3) + 1;
    let display_cursor = if focused { editor.caret() } else { cursor };
    let width = (rw as usize).saturating_sub(gutter);
    let cursor_line = {
        let l = doc.text.char_to_line(display_cursor.min(len));
        l.min(line_count.saturating_sub(1))
    };

    // Selections and extra cursors only make sense in the focused window.
    let mut sels: Vec<(usize, usize)> = Vec::new();
    let mut curs: Vec<usize> = Vec::new();
    if focused {
        for &(a, c) in std::iter::once(&(anchor, cursor)).chain(extra.iter()) {
            if a != c {
                sels.push((
                    position::grapheme_floor(doc.text.slice(..), a.min(c).min(len)),
                    position::grapheme_ceil(doc.text.slice(..), a.max(c).min(len)),
                ));
            }
        }
        curs = extra
            .iter()
            .map(|&(a, c)| {
                if editor.inclusive() && a < c {
                    position::prev_grapheme_boundary(doc.text.slice(..), c)
                } else {
                    c.min(len)
                }
            })
            .collect();
        // The bracket matching the one under the cursor glows like a cursor.
        if let Some(m) = crate::position::matching_bracket_within(
            doc.text.slice(..),
            display_cursor,
            crate::position::SCREEN_SCAN,
        ) {
            curs.push(m);
        }
    }

    let manifest_kind = (!editor.dep_info.is_empty())
        .then(|| {
            doc.path
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .and_then(crate::deps::manifest_kind)
        })
        .flatten();

    let theme = crate::theme::current();
    // Reset foreground only (`Color::Reset`) so the theme background, once
    // set for a row, survives every color change within it.
    let base_bg = theme.bg.unwrap_or(Color::Reset);
    let base_fg = theme.fg.unwrap_or(Color::Reset);

    let wrap = crate::config::soft_wrap()
        .then_some(width)
        .filter(|w| *w > 0);
    // Walk logical lines, each contributing one row or — soft-wrapped — several.
    let mut row = 0usize;
    let mut line_idx = doc.visible_line(view_line);
    // Visual row of `line_idx` to draw next; only the first line starts partway
    // in, and only when the viewport is parked inside a tall wrapped line.
    let mut next_sub = view_row;
    while row < rh as usize {
        // The cursor's line is tinted edge to edge, every wrapped row of it.
        let active = focused && line_idx == cursor_line;
        let row_bg = theme.line_bg.filter(|_| active).unwrap_or(base_bg);
        queue!(
            out,
            cursor::MoveTo(rx, ry + row as u16),
            ResetColor,
            SetBackgroundColor(row_bg)
        )?;

        if line_idx >= line_count {
            queue!(
                out,
                SetForegroundColor(theme.gutter),
                Print("~"),
                Print(" ".repeat((rw as usize).saturating_sub(1))),
                ResetColor
            )?;
            row += 1;
            line_idx += 1;
            continue;
        }

        let line = doc.line(line_idx);
        let line_len = doc.line_len(line_idx);
        let offsets = match wrap {
            Some(w) => crate::position::wrap_offsets(line, w, tab_width()),
            None => vec![0],
        };
        let sub_row = next_sub.min(offsets.len() - 1);
        let from = offsets[sub_row];
        let to = offsets.get(sub_row + 1).copied().unwrap_or(line_len);
        let last_row = sub_row + 1 == offsets.len();

        // Continuation rows leave the gutter blank, so the line numbers still
        // read as one number per line.
        let number = if sub_row == 0 {
            format!("{:>width$}", line_idx + 1, width = gutter - 1)
        } else {
            " ".repeat(gutter - 1)
        };
        // The gutter's last column, between number and text, carries the
        // change marker against the last ivaldi seal.
        let (sign, sign_color) = match doc.vcs.mark(line_idx) {
            crate::vcs::Mark::Added => ("▎", Color::Green),
            crate::vcs::Mark::Modified => ("▎", Color::Blue),
            crate::vcs::Mark::DeletedAbove if sub_row == 0 => ("▔", Color::Red),
            _ => (" ", theme.gutter),
        };
        // A diagnostic on the line colors its number: red error, yellow warning.
        let diag_color = diags
            .iter()
            .filter(|d| d.line == line_idx)
            .map(|d| d.severity)
            .min()
            .map(|s| if s == 1 { Color::Red } else { Color::Yellow });
        if active {
            queue!(out, SetAttribute(Attribute::Bold))?;
        }
        queue!(
            out,
            SetForegroundColor(diag_color.unwrap_or(if active {
                theme.gutter_cursor
            } else {
                theme.line_number
            })),
            Print(number),
            SetAttribute(Attribute::NormalIntensity),
            SetForegroundColor(sign_color),
            Print(sign)
        )?;

        let ls = doc.line_start(line_idx);
        let spans = doc
            .syntax
            .as_ref()
            .map(|s| s.spans.as_slice())
            .unwrap_or(&[]);
        // Whitespace the line ends on, so it can be tinted rather than left
        // invisible — except on the line being typed, where it is just the
        // space you have not finished typing after.
        let trail = (crate::config::trailing_whitespace() && !active)
            .then(|| trailing_start(line, line_len))
            .flatten();
        let style_of = |off: usize| -> Style {
            let p = ls + off;
            let overlay = if curs.contains(&p) {
                ST_CURSOR
            } else if sels.iter().any(|&(f, t)| f <= p && p < t) {
                ST_SEL
            } else if trail.is_some_and(|t| off >= t && off < line_len) {
                ST_TRAIL
            } else {
                ST_NONE
            };
            // The language server's semantic tokens, where it sent one,
            // know more than the grammar does.
            let group = match crate::syntax::group_at(&doc.semantic, p) {
                0 => crate::syntax::group_at(spans, p),
                g => g,
            };
            let fg = crate::syntax::color(group);
            (overlay, fg, crate::syntax::attrs(group))
        };

        let runs = styled_visible(
            line,
            from..to,
            line_len,
            last_row,
            view_col,
            width,
            style_of,
        );
        let mut printed = 0usize;
        for ((overlay, fg, attrs), s) in runs {
            printed += display_width(&s);
            queue!(out, SetForegroundColor(fg.unwrap_or(base_fg)))?;
            if attrs & crate::syntax::BOLD != 0 {
                queue!(out, SetAttribute(Attribute::Bold))?;
            }
            if attrs & crate::syntax::ITALIC != 0 {
                queue!(out, SetAttribute(Attribute::Italic))?;
            }
            match overlay {
                ST_SEL if monochrome => queue!(out, SetAttribute(Attribute::Reverse))?,
                ST_SEL => queue!(out, SetBackgroundColor(theme.selection))?,
                ST_TRAIL => queue!(out, SetBackgroundColor(Color::DarkRed))?,
                ST_CURSOR => queue!(out, SetAttribute(Attribute::Reverse))?,
                _ => {}
            }
            queue!(out, Print(s))?;
            match overlay {
                ST_SEL if monochrome => queue!(out, SetAttribute(Attribute::NoReverse))?,
                ST_SEL | ST_TRAIL => queue!(out, SetBackgroundColor(row_bg))?,
                ST_CURSOR => queue!(out, SetAttribute(Attribute::NoReverse))?,
                _ => {}
            }
            if attrs & crate::syntax::BOLD != 0 {
                queue!(out, SetAttribute(Attribute::NormalIntensity))?;
            }
            if attrs & crate::syntax::ITALIC != 0 {
                queue!(out, SetAttribute(Attribute::NoItalic))?;
            }
        }
        // Package manifests: the dependency's current version, and the newer
        // one on its registry when there is one — like the diagnostics,
        // virtual text.
        if let (Some(kind), true) = (manifest_kind, last_row) {
            let head: String = doc.line(line_idx).chars().take(200).collect();
            let dep = crate::deps::line_dep(kind, &head)
                .and_then(|name| editor.dep_info.get(&(kind, name)));
            if let Some((locked, latest)) = dep {
                let mut avail = width.saturating_sub(printed);
                let mut badge = |text: String, color: Color| -> std::io::Result<()> {
                    let w = display_width(&text);
                    if w < avail {
                        avail -= w;
                        printed += w;
                        queue!(out, SetForegroundColor(color), Print(text))?;
                    }
                    Ok(())
                };
                if let Some(l) = locked {
                    badge(format!("  ✓ {l}"), Color::Cyan)?;
                }
                let newer = match (locked, latest) {
                    (Some(l), Some(n)) => crate::deps::semver_key(n) > crate::deps::semver_key(l),
                    (None, Some(_)) => true,
                    _ => false,
                };
                if newer {
                    badge(format!("  ↑ {}", latest.as_deref().unwrap()), Color::Yellow)?;
                }
            }
        }

        // Inlay hints, after the text rather than inside it: an inline one
        // would move every column after it away from where the cursor math
        // puts it. Each names the identifier it is about.
        // ponytail: end-of-line only; inline needs position.rs to learn
        // about virtual text.
        if last_row && crate::config::inlay_hints() && !doc.inlay_hints.is_empty() {
            let from = doc.inlay_hints.partition_point(|h| h.0 < ls);
            let hints: Vec<String> = doc.inlay_hints[from..]
                .iter()
                .take_while(|h| h.0 <= ls + line_len)
                .map(|(p, label)| {
                    let mut start = p - ls;
                    while start > 0 && {
                        let c = line.char(start - 1);
                        c.is_alphanumeric() || c == '_'
                    } {
                        start -= 1;
                    }
                    let name: String = line.slice(start..p - ls).chars().collect();
                    let sep = if name.is_empty() || label.starts_with(':') {
                        ""
                    } else {
                        " "
                    };
                    format!("{name}{sep}{label}")
                })
                .collect();
            if !hints.is_empty() {
                let mut text = format!("  {}", hints.join("  "));
                let avail = width.saturating_sub(printed);
                while display_width(&text) > avail {
                    if text.pop().is_none() {
                        break;
                    }
                }
                if !text.trim().is_empty() {
                    printed += display_width(&text);
                    queue!(
                        out,
                        SetForegroundColor(theme.gutter),
                        SetAttribute(Attribute::Italic),
                        Print(text),
                        SetAttribute(Attribute::NoItalic)
                    )?;
                }
            }
        }

        // A closed fold says how much it is hiding.
        let folded = doc.next_line(line_idx) - line_idx - 1;
        if last_row && folded > 0 {
            let text = format!("  ⋯ {folded} lines");
            let w = display_width(&text);
            if printed + w <= width {
                queue!(out, SetForegroundColor(theme.gutter), Print(text))?;
                printed += w;
            }
        }

        // The line's worst diagnostic, inline after the text (virtual text).
        let inline = last_row
            .then(|| {
                diags
                    .iter()
                    .filter(|d| d.line == line_idx)
                    .min_by_key(|d| d.rank())
            })
            .flatten();
        if let Some(d) = inline {
            let avail = width.saturating_sub(printed);
            if avail > 8 {
                let color = match d.severity {
                    1 => Color::Red,
                    2 => Color::Yellow,
                    _ => Color::Cyan,
                };
                // The message, then the first suggestion that came with it,
                // for as far as the window goes.
                let mut parts = vec![(color, format!("  ■ {}", d.message))];
                if let Some(note) = d.notes().next() {
                    parts.push((Color::Cyan, format!("  ➜ {note}")));
                }
                let mut w = 0;
                for (color, part) in parts {
                    let mut text = String::new();
                    for ch in part.chars().map(flat) {
                        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                        if w + cw > avail {
                            break;
                        }
                        text.push(ch);
                        w += cw;
                    }
                    queue!(out, SetForegroundColor(color), Print(text))?;
                }
                printed += w;
            }
        }
        // Pad to the window edge; UntilNewLine would bleed into a neighbour.
        if printed < width {
            queue!(out, Print(" ".repeat(width - printed)))?;
        }
        queue!(out, ResetColor)?;

        // Indent guides, drawn over the blanks they stand in: on a line's
        // first row, at each indent level its leading whitespace covers.
        if sub_row == 0 && crate::config::indent_guides() {
            let unit = tab_width().max(1);
            let x0 = rx as usize + gutter;
            let mut level = 0;
            while level < indent_cols(doc, line_idx) {
                let p = ls + position::display_col_to_char(line, level, tab_width());
                let blank = p >= ls + line_len || matches!(doc.text.char(p), ' ' | '\t');
                let covered = sels.iter().any(|&(f, t)| f <= p && p < t)
                    || curs.contains(&p)
                    || trail.is_some_and(|t| p - ls >= t);
                if level >= view_col && level < view_col + width && blank && !covered {
                    queue!(
                        out,
                        cursor::MoveTo((x0 + level - view_col) as u16, ry + row as u16),
                        SetBackgroundColor(row_bg),
                        SetForegroundColor(theme.gutter),
                        Print("│"),
                        ResetColor
                    )?;
                }
                level += unit;
            }
        }

        row += 1;
        if last_row {
            line_idx = doc.next_line(line_idx);
            next_sub = 0;
        } else {
            next_sub = sub_row + 1;
        }
    }

    Ok(())
}

/// How many display columns of indentation `line` sits at, for its guides.
/// A blank line borrows the lesser indent of its neighbours, so the guides
/// of a block run unbroken through a blank line inside it.
fn indent_cols(doc: &crate::document::Document, line: usize) -> usize {
    let own = |l: usize| -> Option<usize> {
        let slice = doc.line(l);
        let len = doc.line_len(l);
        let lead = (0..len).find(|&i| !matches!(slice.char(i), ' ' | '\t'))?;
        Some(position::char_to_display_col(slice, lead, tab_width()))
    };
    if let Some(cols) = own(line) {
        return cols;
    }
    // ponytail: neighbours looked for within 64 lines; a longer blank run
    // simply goes unguided.
    let count = doc.line_count();
    let below = (line + 1..count.min(line + 64)).find_map(own);
    let above = (line.saturating_sub(64)..line).rev().find_map(own);
    match (above, below) {
        (Some(a), Some(b)) => a.min(b),
        _ => 0,
    }
}

/// The markdown preview pane: rows of styled spans built by `markdown.rs`,
/// with a one-column left margin so the text doesn't touch the separator.
fn render_preview(
    editor: &Editor,
    rect: crate::editor::Rect,
    out: &mut impl Write,
) -> std::io::Result<()> {
    let (rx, ry, rw, rh) = rect;
    let Some(preview) = &editor.preview else {
        return Ok(());
    };
    let theme = crate::theme::current();
    let base_bg = theme.bg.unwrap_or(Color::Reset);
    let width = rw as usize;

    for row in 0..rh as usize {
        queue!(
            out,
            cursor::MoveTo(rx, ry + row as u16),
            ResetColor,
            SetBackgroundColor(base_bg)
        )?;
        let Some(line) = preview.rows.get(preview.scroll + row) else {
            queue!(out, Print(" ".repeat(width)))?;
            continue;
        };
        let fill = line.bg.unwrap_or(base_bg);
        let base_fg = theme.fg.unwrap_or(Color::Reset);
        queue!(out, SetBackgroundColor(fill), Print(" "))?;
        let mut printed = 1usize;
        for span in &line.spans {
            // Clip at the window edge a whole character at a time; half a wide
            // glyph corrupts every column after it.
            let mut text = String::new();
            for c in span.text.chars() {
                let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                if printed + w > width {
                    break;
                }
                printed += w;
                text.push(c);
            }
            queue!(
                out,
                SetBackgroundColor(span.style.bg.unwrap_or(fill)),
                SetForegroundColor(span.style.fg.unwrap_or(base_fg))
            )?;
            for (bit, on, _) in ATTRS {
                if span.style.attrs & bit != 0 {
                    queue!(out, SetAttribute(on))?;
                }
            }
            queue!(out, Print(text))?;
            for (bit, _, off) in ATTRS {
                if span.style.attrs & bit != 0 {
                    queue!(out, SetAttribute(off))?;
                }
            }
            if printed >= width {
                break;
            }
        }
        queue!(
            out,
            SetBackgroundColor(fill),
            Print(" ".repeat(width.saturating_sub(printed))),
            ResetColor
        )?;
    }
    Ok(())
}

/// The shell split: the emulated screen's cells, with the theme's colors
/// standing in for the terminal defaults. Runs of one style go out as one
/// print, so a plain prompt line costs a handful of escapes.
fn render_terminal(
    editor: &Editor,
    rect: crate::editor::Rect,
    out: &mut impl Write,
) -> std::io::Result<()> {
    use crate::vt::{self, Col};

    let (rx, ry, rw, rh) = rect;
    let Some(term) = &editor.terminal else {
        return Ok(());
    };
    let theme = crate::theme::current();
    let base_bg = theme.bg.unwrap_or(Color::Reset);
    let base_fg = theme.fg.unwrap_or(Color::Reset);
    let color = |c: Col, default: Color| match c {
        Col::Default => default,
        Col::Idx(n) => ansi_color(n),
        Col::Rgb(r, g, b) => Color::Rgb { r, g, b },
    };
    let (_, rows) = term.screen.size();
    let width = rw as usize;

    for row in 0..rh as usize {
        queue!(
            out,
            cursor::MoveTo(rx, ry + row as u16),
            SetAttribute(Attribute::Reset),
            SetBackgroundColor(base_bg),
            SetForegroundColor(base_fg)
        )?;
        if row >= rows {
            queue!(out, Print(" ".repeat(width)))?;
            continue;
        }
        let mut printed = 0usize;
        let mut current: Option<(Color, Color, u8)> = None;
        let mut run = String::new();
        for cell in term.screen.row(term.scroll, row) {
            if cell.is_wide_tail() {
                continue;
            }
            let w = unicode_width::UnicodeWidthChar::width(cell.ch).unwrap_or(1);
            if printed + w > width {
                break;
            }
            let (mut fg, mut bg) = (color(cell.fg, base_fg), color(cell.bg, base_bg));
            if cell.attrs & vt::REVERSE != 0 {
                std::mem::swap(&mut fg, &mut bg);
            }
            let style = (fg, bg, cell.attrs & !vt::REVERSE);
            if current != Some(style) {
                if !run.is_empty() {
                    queue!(out, Print(std::mem::take(&mut run)))?;
                }
                queue!(
                    out,
                    SetAttribute(Attribute::Reset),
                    SetForegroundColor(fg),
                    SetBackgroundColor(bg)
                )?;
                for (bit, attr) in [
                    (vt::BOLD, Attribute::Bold),
                    (vt::DIM, Attribute::Dim),
                    (vt::ITALIC, Attribute::Italic),
                    (vt::UNDERLINE, Attribute::Underlined),
                    (vt::STRIKE, Attribute::CrossedOut),
                ] {
                    if style.2 & bit != 0 {
                        queue!(out, SetAttribute(attr))?;
                    }
                }
                current = Some(style);
            }
            run.push(cell.ch);
            printed += w;
        }
        queue!(
            out,
            Print(run),
            SetAttribute(Attribute::Reset),
            SetBackgroundColor(base_bg),
            Print(" ".repeat(width.saturating_sub(printed)))
        )?;
    }
    queue!(out, ResetColor)
}

/// An indexed terminal color. The first sixteen go out by name so the
/// user's own palette applies; the rest are the 256-color cube.
fn ansi_color(n: u8) -> Color {
    match n {
        0 => Color::Black,
        1 => Color::DarkRed,
        2 => Color::DarkGreen,
        3 => Color::DarkYellow,
        4 => Color::DarkBlue,
        5 => Color::DarkMagenta,
        6 => Color::DarkCyan,
        7 => Color::Grey,
        8 => Color::DarkGrey,
        9 => Color::Red,
        10 => Color::Green,
        11 => Color::Yellow,
        12 => Color::Blue,
        13 => Color::Magenta,
        14 => Color::Cyan,
        15 => Color::White,
        n => Color::AnsiValue(n),
    }
}

/// Markdown attribute bit -> the escape that turns it on, and the one that
/// turns it off again without resetting the colors around it.
const ATTRS: [(u8, Attribute, Attribute); 4] = [
    (
        crate::markdown::BOLD,
        Attribute::Bold,
        Attribute::NormalIntensity,
    ),
    (
        crate::markdown::ITALIC,
        Attribute::Italic,
        Attribute::NoItalic,
    ),
    (
        crate::markdown::UNDERLINE,
        Attribute::Underlined,
        Attribute::NoUnderline,
    ),
    (
        crate::markdown::STRIKE,
        Attribute::CrossedOut,
        Attribute::NotCrossedOut,
    ),
];

fn display_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Where a line's trailing whitespace begins, if it has any and isn't blank.
fn trailing_start(line: RopeSlice, line_len: usize) -> Option<usize> {
    let mut at = line_len;
    while at > 0 && matches!(line.char(at - 1), ' ' | '\t') {
        at -= 1;
    }
    (at > 0 && at < line_len).then_some(at)
}

/// Render the chars `range` of a line as runs of equally-styled text, where
/// `style_of` maps a char offset within the line to its style. The range is
/// the whole line when nothing wraps, and one visual row of it when soft wrap
/// is on — columns are measured from the start of the range either way.
///
/// Tabs expand to spaces, and wide characters straddling either edge of the
/// viewport are replaced with spaces rather than being cut in half — a
/// half-drawn wide character corrupts every column after it. On a line's last
/// row the newline gets one extra column when styled, so a selected line
/// ending or a cursor sitting on it is visible.
fn styled_visible(
    line: RopeSlice,
    range: std::ops::Range<usize>,
    line_len: usize,
    last_row: bool,
    view_col: usize,
    width: usize,
    style_of: impl Fn(usize) -> Style,
) -> Vec<(Style, String)> {
    let mut runs: Vec<(Style, String)> = Vec::new();
    let push = |runs: &mut Vec<(Style, String)>, style: Style, piece: &str| match runs.last_mut() {
        Some((last, buf)) if *last == style => buf.push_str(piece),
        _ => runs.push((style, piece.to_string())),
    };

    let right_edge = view_col + width;
    let mut col = 0usize;

    let text: String = line
        .chars_at(range.start.min(line.len_chars()))
        .take(range.end.saturating_sub(range.start))
        .take_while(|&c| c != '\n' && c != '\r')
        .collect();
    let mut i = range.start;
    for grapheme in text.graphemes(true) {
        let grapheme_i = i;
        i += grapheme.chars().count();
        let start = col;
        let w = if grapheme == "\t" {
            position::char_width('\t', col, tab_width())
        } else {
            UnicodeWidthStr::width(grapheme)
        };
        col += w;

        if col <= view_col {
            continue; // entirely left of the viewport
        }
        if start >= right_edge {
            break; // entirely right of it
        }

        let style = style_of(grapheme_i);
        if grapheme == "\t" || start < view_col || col > right_edge {
            let from = start.max(view_col);
            let to = col.min(right_edge);
            for _ in from..to {
                push(&mut runs, style, " ");
            }
        } else {
            push(&mut runs, style, grapheme);
        }
    }

    if last_row && col >= view_col && col < right_edge {
        let style = style_of(line_len);
        if style.0 != ST_NONE && style.0 != ST_TRAIL {
            push(&mut runs, style, " ");
        }
    }

    runs
}

/// The status line, NvCrow-style: a colored mode segment with a powerline
/// chevron on the left, the file beside it, and chevroned pills for cursor
/// position and progress on the right. Without icons the chevrons vanish
/// and the segments stand on their colors alone.
fn render_status_line(editor: &Editor, out: &mut impl Write) -> std::io::Result<()> {
    let row = editor.size.1.saturating_sub(2);
    let width = editor.size.0 as usize;
    let doc = editor.doc();
    let theme = crate::theme::current();

    let (label, accent) = if editor.block.is_some() && editor.mode == Mode::Normal {
        ("BLOCK", Color::Magenta)
    } else if editor.extend && editor.mode == Mode::Normal {
        ("SELECT", Color::Magenta)
    } else if editor.linewise.is_some() && editor.mode == Mode::Normal {
        ("LINE", Color::Magenta)
    } else {
        match editor.mode {
            Mode::Normal => ("NORMAL", Color::Blue),
            Mode::Insert => ("INSERT", Color::Green),
            Mode::Command => ("COMMAND", Color::Yellow),
            Mode::Search => ("SEARCH", Color::Yellow),
            Mode::Picker => ("PICKER", Color::Yellow),
            Mode::Terminal => ("TERM", Color::Cyan),
        }
    };
    let (lsep, rsep) = if crate::config::icons() {
        ("\u{e0b0}", "\u{e0b2}")
    } else {
        ("", "")
    };
    let bar_bg = theme.popup_bg;
    let fg = theme.fg.unwrap_or(Color::Reset);

    // Base coat, then segments over it.
    queue!(
        out,
        cursor::MoveTo(0, row),
        ResetColor,
        SetBackgroundColor(bar_bg),
        Print(" ".repeat(width))
    )?;

    let term = editor
        .terminal
        .as_ref()
        .filter(|_| editor.terminal_focused());
    let file = match term {
        Some(t) => format!(" {}", t.label()),
        None => format!(" {}{}", doc.name(), if doc.modified { " [+]" } else { "" }),
    };
    queue!(
        out,
        cursor::MoveTo(0, row),
        SetAttribute(Attribute::Bold),
        SetBackgroundColor(accent),
        SetForegroundColor(Color::Black),
        Print(format!(" {label} ")),
        SetAttribute(Attribute::Reset),
        SetBackgroundColor(bar_bg),
        SetForegroundColor(accent),
        Print(lsep),
        SetForegroundColor(fg),
        Print(&file)
    )?;

    // Diagnostic counts for this buffer: ● errors, ▲ warnings.
    let (errs, warns) = doc
        .path
        .as_ref()
        .and_then(|p| p.canonicalize().ok())
        .and_then(|p| editor.diagnostics.get(&p))
        .map(|ds| {
            ds.iter().fold((0usize, 0usize), |(e, w), d| {
                if d.severity == 1 {
                    (e + 1, w)
                } else {
                    (e, w + 1)
                }
            })
        })
        .unwrap_or((0, 0));
    let mut diag_w = 0;
    if errs > 0 {
        let s = format!(" ● {errs}");
        diag_w += s.chars().count();
        queue!(out, SetForegroundColor(Color::Red), Print(s))?;
    }
    if warns > 0 {
        let s = format!(" ▲ {warns}");
        diag_w += s.chars().count();
        queue!(out, SetForegroundColor(Color::Yellow), Print(s))?;
    }
    // Changes since the last ivaldi seal: added, modified, deleted lines.
    let (added, modified, deleted) = doc.vcs.stats;
    for (n, sign, color) in [
        (added, '+', Color::Green),
        (modified, '~', Color::Blue),
        (deleted, '-', Color::Red),
    ] {
        if n > 0 && term.is_none() {
            let s = format!(" {sign}{n}");
            diag_w += s.chars().count();
            queue!(out, SetForegroundColor(color), Print(s))?;
        }
    }

    // Right side: transient input state, then the pills.
    let reg = match (editor.awaiting_register, editor.active_register) {
        (true, _) => "\"".to_string(),
        (_, Some(c)) => format!("\"{c}"),
        _ => String::new(),
    };
    let pending: String = editor
        .pending
        .iter()
        .map(|k| k.display())
        .collect::<Vec<_>>()
        .join(" ");
    let count = editor.count.map(|n| n.to_string()).unwrap_or_default();
    let cursors = match doc.extra.len() {
        0 => String::new(),
        n => format!("{} cursors  ", n + 1),
    };
    let ft = doc
        .path
        .as_deref()
        .map(crate::lsp::language_id)
        .unwrap_or("");
    let recording = match &editor.macro_rec {
        Some((r, _)) => format!("rec @{r}  "),
        None => String::new(),
    };
    let mut info = format!("{recording}{cursors}{reg}{count}{pending}");
    if !info.is_empty() {
        info.push_str("  ");
    }
    // Shown only while a server is up for this buffer; absence is the "no LSP"
    // state, so nothing is drawn otherwise.
    let lsp_seg = if !editor.lsp_active() {
        String::new()
    } else if crate::config::icons() {
        "\u{f085} lsp  ".to_string()
    } else {
        "lsp  ".to_string()
    };

    // Filetype segment: the tree's icon and color, so both agree on what a
    // file is. Empty for a scratch buffer or an extensionless file. The
    // terminal shows its shell there instead.
    let (ft_seg, ft_color) = if let Some(t) = term {
        let icon = if crate::config::icons() {
            "\u{f120} "
        } else {
            ""
        };
        (
            format!("{icon}{}  ", t.name),
            theme.syntax[4].unwrap_or(Color::Cyan),
        )
    } else if ft.is_empty() {
        (String::new(), fg)
    } else {
        let (icon, color) = file_icon(&doc.name(), false, false);
        if crate::config::icons() {
            (format!("{icon} {ft}  "), color)
        } else {
            (format!("{ft}  "), color)
        }
    };

    let (pos, pct) = match term {
        // The shell's cursor, and how far back into its history you are.
        Some(t) => {
            let (row, col) = t.screen.cursor();
            let back = if t.scroll == 0 {
                " live ".to_string()
            } else {
                format!(" ↑{} ", t.scroll)
            };
            (format!(" {}:{} ", row + 1, col + 1), back)
        }
        None => {
            let line = doc.text.char_to_line(editor.caret());
            (
                format!(
                    " {}  {}/{} ",
                    editor.cursor_indicator(),
                    editor.current + 1,
                    editor.documents.len()
                ),
                format!(
                    " {}% ",
                    ((line + 1) * 100 / doc.line_count().max(1)).min(100)
                ),
            )
        }
    };

    let left_w = 2 + label.chars().count() + lsep.chars().count() + file.chars().count() + diag_w;
    let right_w = info.chars().count()
        + lsp_seg.chars().count()
        + ft_seg.chars().count()
        + rsep.chars().count() * 2
        + pos.chars().count()
        + pct.chars().count();
    if left_w + right_w < width {
        queue!(
            out,
            cursor::MoveTo((width - right_w) as u16, row),
            SetBackgroundColor(bar_bg),
            SetForegroundColor(fg),
            Print(&info),
            SetForegroundColor(Color::Green),
            Print(&lsp_seg),
            SetForegroundColor(ft_color),
            Print(&ft_seg),
            SetForegroundColor(theme.selection),
            Print(rsep),
            SetBackgroundColor(theme.selection),
            SetForegroundColor(fg),
            Print(&pos),
            SetForegroundColor(accent),
            Print(rsep),
            SetAttribute(Attribute::Bold),
            SetBackgroundColor(accent),
            SetForegroundColor(Color::Black),
            Print(&pct),
            SetAttribute(Attribute::Reset)
        )?;
    }
    queue!(out, ResetColor)
}

/// The file tree sidebar: indented rows, `▸`/`▾` on directories, the
/// selected row reversed while the tree has focus.
fn render_tree(editor: &Editor, out: &mut impl Write) -> std::io::Result<()> {
    let Some(tree) = &editor.tree else {
        return Ok(());
    };
    let w = editor.tree_width() as usize;
    if w < 4 {
        return Ok(());
    }
    let inner = w - 1; // last column is the separator
    let height = editor.size.1.saturating_sub(2) as usize;
    let theme = crate::theme::current();

    let start = tree
        .selected
        .saturating_sub(height.saturating_sub(1).min(tree.selected));
    for row in 0..height {
        queue!(
            out,
            cursor::MoveTo(0, row as u16),
            ResetColor,
            SetBackgroundColor(theme.bg.unwrap_or(Color::Reset))
        )?;
        let mut printed = 0usize;
        if let Some(r) = tree.rows.get(start + row) {
            let idx = start + row;
            let indent = " ".repeat(r.depth);
            let marker = if r.is_dir {
                match (crate::config::icons(), r.expanded) {
                    (true, true) => "\u{f107} ",  //  angle-down
                    (true, false) => "\u{f105} ", //  angle-right
                    (false, true) => "▾ ",
                    (false, false) => "▸ ",
                }
            } else {
                "  "
            };
            let (icon, icon_color) = file_icon(&r.name, r.is_dir, r.expanded);
            let icon = if crate::config::icons() {
                format!("{icon} ")
            } else {
                String::new()
            };
            if idx == tree.selected && editor.tree_focused {
                let line: String = format!("{indent}{marker}{icon}{}", r.name)
                    .chars()
                    .take(inner)
                    .collect();
                queue!(
                    out,
                    SetAttribute(Attribute::Reverse),
                    Print(format!("{line:<inner$}")),
                    SetAttribute(Attribute::Reset),
                    SetBackgroundColor(theme.bg.unwrap_or(Color::Reset))
                )?;
                printed = inner;
            } else {
                // Root header in the accent, directories highlighted, files
                // plain — with the icon in its filetype color.
                let name_color = if idx == 0 {
                    theme.border
                } else if r.is_dir {
                    theme.gutter_cursor
                } else {
                    theme.fg.unwrap_or(Color::Reset)
                };
                let mut budget = inner;
                let take = |s: &str, budget: &mut usize| -> String {
                    let t: String = s.chars().take(*budget).collect();
                    *budget -= t.chars().count();
                    t
                };
                let lead = take(&format!("{indent}{marker}"), &mut budget);
                let icon = take(&icon, &mut budget);
                let name = take(&r.name, &mut budget);
                queue!(
                    out,
                    SetForegroundColor(theme.gutter),
                    Print(lead),
                    SetForegroundColor(icon_color),
                    Print(icon),
                    SetForegroundColor(name_color),
                    Print(name)
                )?;
                printed = inner - budget;
            }
        }
        queue!(
            out,
            Print(" ".repeat(inner - printed)),
            SetForegroundColor(theme.gutter),
            Print("│"),
            ResetColor
        )?;
    }
    Ok(())
}

/// The popup picker: a reversed title/query row, then the filtered list.
/// Pickers share the prompt popup's bordered look: title in the top border,
/// the query where the command line sits, then the list in the same walls.
fn render_picker(editor: &Editor, out: &mut impl Write) -> std::io::Result<()> {
    let Some(picker) = &editor.picker else {
        return Ok(());
    };
    let (x, y, w, h) = editor.picker_rect();
    draw_popup(
        out,
        x,
        y,
        w,
        &format!(
            " {}{} ",
            picker.title,
            if picker.searching() { " …" } else { "" }
        ),
        &format!(" ▸ {}", picker.query),
    )?;

    let list_h = (h as usize).saturating_sub(4).max(1);
    let start = picker
        .selected
        .saturating_sub(list_h.saturating_sub(1).min(picker.selected));
    let start = start.min(picker.filtered.len().saturating_sub(list_h));
    let end = (start + list_h).min(picker.filtered.len());
    let rows: Vec<String> = picker.filtered[start..end]
        .iter()
        .map(|&idx| {
            let item = &picker.items[idx];
            if item.detail.is_empty() {
                format!(" {}", item.label)
            } else {
                format!(" {}  · {}", item.label, item.detail)
            }
        })
        .collect();
    let selected = (!picker.filtered.is_empty()).then(|| picker.selected - start);
    draw_box_list(out, x, y + 2, w, &rows, selected)
}

/// The start screen: a logo and the keys worth knowing, drawn over the
/// untouched startup buffer. Purely informative — every key acts normally.
fn render_splash(editor: &Editor, out: &mut impl Write) -> std::io::Result<()> {
    if !editor.show_splash() {
        return Ok(());
    }
    const LOGO: &[&str] = &[
        " ██████╗██████╗  ██████╗ ██╗    ██╗",
        "██╔════╝██╔══██╗██╔═══██╗██║    ██║",
        "██║     ██████╔╝██║   ██║██║ █╗ ██║",
        "██║     ██╔══██╗██║   ██║██║███╗██║",
        "╚██████╗██║  ██║╚██████╔╝╚███╔███╔╝",
        " ╚═════╝╚═╝  ╚═╝ ╚═════╝  ╚══╝╚══╝ ",
    ];
    const ENTRIES: &[(&str, &str)] = &[
        ("Find file", "find_files"),
        ("Recent files", "recent_files"),
        ("Grep text", "grep_text"),
        ("File tree", "tree_toggle"),
        ("Command palette", "command_palette"),
        ("Pick theme", "theme_picker"),
        ("Quit", "quit"),
    ];
    let tagline = concat!(
        "crow v",
        env!("CARGO_PKG_VERSION"),
        "  ·  :help for everything"
    );

    let (wx, wy, ww, wh) = editor.focused_rect();
    let total = LOGO.len() + 1 + ENTRIES.len() + 1 + 1;
    let logo_w = LOGO[0].chars().count();
    if (wh as usize) < total + 2 || (ww as usize) < logo_w + 2 {
        return Ok(()); // window too small for decoration
    }
    let theme = crate::theme::current();
    // Text cells must sit on the same background the area was filled with.
    queue!(out, SetBackgroundColor(theme.bg.unwrap_or(Color::Reset)))?;
    let mut y = wy + ((wh as usize - total) / 2) as u16;

    for row in LOGO {
        let x = wx + ((ww as usize - logo_w) / 2) as u16;
        queue!(
            out,
            cursor::MoveTo(x, y),
            SetForegroundColor(theme.border),
            Print(row)
        )?;
        y += 1;
    }
    y += 1;

    let entry_w = 32;
    let x = wx + ((ww as usize).saturating_sub(entry_w) / 2) as u16;
    for (label, command) in ENTRIES {
        let keys = editor
            .keymaps
            .normal
            .binding_of(command)
            .unwrap_or_default();
        let (icon, color) = leader_hint(command);
        let icon = if crate::config::icons() {
            format!("{icon} ")
        } else {
            String::new()
        };
        queue!(
            out,
            cursor::MoveTo(x, y),
            SetForegroundColor(color),
            Print(icon),
            SetForegroundColor(theme.fg.unwrap_or(Color::Reset)),
            Print(format!("{label:<17}")),
            SetForegroundColor(color),
            Print(format!("{keys:>12}"))
        )?;
        y += 1;
    }
    y += 1;

    let x = wx + ((ww as usize).saturating_sub(tagline.chars().count()) / 2) as u16;
    queue!(
        out,
        cursor::MoveTo(x, y),
        SetForegroundColor(theme.gutter),
        SetAttribute(Attribute::Italic),
        Print(tagline),
        SetAttribute(Attribute::Reset),
        ResetColor
    )
}

/// Which-key: a pending multi-key sequence (the space leader, C-w, g…)
/// shows its continuations in a panel above the status line, column-major
/// like which-key: `key → command`.
fn render_pending_keys(editor: &Editor, out: &mut impl Write) -> std::io::Result<()> {
    if editor.mode != Mode::Normal || editor.pending.is_empty() {
        return Ok(());
    }
    let entries = editor.keymaps.normal.continuations(&editor.pending);
    if entries.is_empty() {
        return Ok(());
    }
    let (w, h) = editor.size;
    let rows = entries.len().div_ceil(3);
    let cols = entries.len().div_ceil(rows);
    let col_w = (w as usize) / cols.max(1);
    let icons = crate::config::icons();
    let name_w = col_w.saturating_sub(if icons { 15 } else { 13 });
    let theme = crate::theme::current();
    let top = h.saturating_sub(2).saturating_sub(rows as u16);
    for r in 0..rows {
        let y = top + r as u16;
        queue!(
            out,
            cursor::MoveTo(0, y),
            SetBackgroundColor(theme.popup_bg),
            Print(" ".repeat(w as usize))
        )?;
        for c in 0..cols {
            let Some((key, name)) = entries.get(c * rows + r) else {
                continue;
            };
            let (icon, color) = leader_hint(name);
            let icon = if icons {
                format!("{icon} ")
            } else {
                String::new()
            };
            let name: String = name.chars().take(name_w).collect();
            queue!(
                out,
                cursor::MoveTo((c * col_w) as u16 + 1, y),
                SetAttribute(Attribute::Bold),
                SetForegroundColor(color),
                Print(format!("{key:>8}")),
                SetAttribute(Attribute::Reset),
                SetBackgroundColor(theme.popup_bg),
                SetForegroundColor(theme.gutter),
                Print(" → "),
                SetForegroundColor(color),
                Print(icon),
                SetForegroundColor(theme.fg.unwrap_or(Color::Reset)),
                Print(name)
            )?;
        }
        queue!(out, ResetColor)?;
    }
    Ok(())
}

/// Icon and accent color for a leader-bar entry. Colors come from the
/// current theme's syntax palette so every theme keeps its own look.
fn leader_hint(name: &str) -> (&'static str, Color) {
    let theme = crate::theme::current();
    let syn = |i: usize, fallback: Color| theme.syntax[i].unwrap_or(fallback);
    match name {
        "…" => ("\u{f101}", theme.border),                      //  group
        "save" => ("\u{f0c7}", syn(2, Color::Green)),           //  floppy
        "quit" => ("\u{f011}", Color::Red),                     //  power
        "find_files" => ("\u{f002}", syn(4, Color::Cyan)),      //  search
        "grep_text" => ("\u{f15c}", syn(2, Color::Green)),      //  file-text
        "recent_files" => ("\u{f017}", syn(7, Color::Blue)),    //  clock
        "file_explorer" => ("\u{f07b}", syn(5, Color::Yellow)), //  folder
        "tree_toggle" => ("\u{f07c}", syn(5, Color::Yellow)),   //  open folder
        "command_palette" => ("\u{f489}", syn(3, Color::Magenta)), //  terminal
        "theme_picker" => ("\u{f043}", syn(7, Color::Blue)),    //  tint
        "terminal" => ("\u{f120}", syn(4, Color::Cyan)),        //  terminal
        n if n.starts_with("split") => ("\u{f0db}", syn(4, Color::Cyan)), //  columns
        _ => ("\u{f013}", syn(6, Color::DarkYellow)),           //  gear
    }
}

/// The `:help` window: the shared bordered box, with keys, command, and
/// description in aligned, individually colored columns.
fn render_help(editor: &Editor, out: &mut impl Write) -> std::io::Result<()> {
    use crate::commands::HelpLine;
    let Some(scroll) = editor.help_scroll else {
        return Ok(());
    };
    let (x, y, w, h) = editor.help_rect();
    let lines = crate::commands::help_lines(&editor.keymaps.normal);
    let visible = (h as usize).saturating_sub(4).max(1);
    let hint = format!(
        " j/k scroll · esc close · {}–{}/{}",
        scroll + 1,
        (scroll + visible).min(lines.len()),
        lines.len()
    );
    draw_popup(out, x, y, w, " Help ", &hint)?;

    let inner = (w as usize).saturating_sub(2);
    let theme = crate::theme::current();
    let fg = theme.fg.unwrap_or(Color::Reset);
    queue!(
        out,
        cursor::MoveTo(x, y + 2),
        SetBackgroundColor(theme.popup_bg),
        SetForegroundColor(theme.border),
        Print(format!("├{}┤", "─".repeat(inner)))
    )?;
    for (i, line) in lines.iter().skip(scroll).take(visible).enumerate() {
        queue!(
            out,
            cursor::MoveTo(x, y + 3 + i as u16),
            SetForegroundColor(theme.border),
            Print("│")
        )?;
        match line {
            HelpLine::Header(title) => {
                let text: String = format!(" {title}").chars().take(inner).collect();
                queue!(
                    out,
                    SetAttribute(Attribute::Bold),
                    SetForegroundColor(theme.border),
                    Print(format!("{text:<inner$}")),
                    SetAttribute(Attribute::Reset),
                    SetBackgroundColor(theme.popup_bg)
                )?;
            }
            HelpLine::Entry { keys, name, doc } => {
                let mut budget = inner;
                let take = |s: String, budget: &mut usize| -> String {
                    let t: String = s.chars().take(*budget).collect();
                    *budget -= t.chars().count();
                    t
                };
                let keys = take(format!(" {keys:<14} "), &mut budget);
                let name = take(format!("{name:<22} "), &mut budget);
                let doc = take(doc.clone(), &mut budget);
                queue!(
                    out,
                    SetForegroundColor(theme.gutter_cursor),
                    Print(keys),
                    SetForegroundColor(fg),
                    Print(name),
                    SetForegroundColor(theme.gutter),
                    Print(doc),
                    Print(" ".repeat(budget))
                )?;
            }
        }
        queue!(out, SetForegroundColor(theme.border), Print("│"))?;
    }
    queue!(
        out,
        cursor::MoveTo(
            x,
            y + 3 + visible.min(lines.len().saturating_sub(scroll)) as u16
        ),
        Print(format!("╰{}╯", "─".repeat(inner))),
        ResetColor
    )
}

/// The completion menu: a small list anchored at the cursor.
fn render_completion(editor: &Editor, out: &mut impl Write) -> std::io::Result<()> {
    let Some(completion) = &editor.completion else {
        return Ok(());
    };
    if editor.mode != Mode::Insert {
        return Ok(());
    }
    let Some((cx, cy)) = editor.screen_cursor() else {
        return Ok(());
    };

    let shown = completion.items.len().min(8);
    let width = completion
        .items
        .iter()
        .map(|item| item.label.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(8, 40)
        + 2;
    let text_rows = editor.size.1.saturating_sub(2);
    // Below the cursor when there is room, above otherwise.
    let top = if cy + 1 + (shown as u16) <= text_rows {
        cy + 1
    } else {
        cy.saturating_sub(shown as u16)
    };
    let x = cx.min(editor.size.0.saturating_sub(width as u16));

    let start = completion
        .selected
        .saturating_sub(shown.saturating_sub(1).min(completion.selected));
    let popup_bg = crate::theme::current().popup_bg;

    for row in 0..shown {
        let Some(crate::lsp::Candidate { label, .. }) = completion.items.get(start + row) else {
            break;
        };
        let line: String = format!(" {label}").chars().take(width).collect();
        queue!(out, cursor::MoveTo(x, top + row as u16))?;
        if completion.navigated && start + row == completion.selected {
            queue!(
                out,
                SetAttribute(Attribute::Reverse),
                Print(format!("{line:<width$}")),
                SetAttribute(Attribute::Reset)
            )?;
        } else {
            queue!(
                out,
                SetBackgroundColor(popup_bg),
                Print(format!("{line:<width$}")),
                ResetColor
            )?;
        }
    }

    // Docs for the highlighted item, in a panel beside the menu — signature
    // and description straight from the language server.
    if completion.navigated {
        let doc = completion
            .items
            .get(completion.selected)
            .and_then(|item| item.docs.as_ref())
            .filter(|d| !d.is_empty()); // empty = resolve still in flight
        if let Some(doc) = doc {
            let text_w = 44;
            let mut rows = Vec::new();
            for line in doc.lines() {
                wrap_line(line, text_w, &mut rows);
            }
            rows.truncate(12);
            let panel_w = (text_w + 4) as u16;
            let right = x + width as u16;
            let px = if right + panel_w <= editor.size.0 {
                Some(right)
            } else if x >= panel_w {
                Some(x - panel_w)
            } else {
                None // no room on either side
            };
            if let Some(px) = px {
                let top = top.min(editor.size.1.saturating_sub(rows.len() as u16 + 2));
                draw_text_popup(out, px, top, text_w, &rows)?;
            }
        }
    }
    Ok(())
}

/// Word-wrap `line` onto `out` at `width` columns; lines that fit (code
/// examples with their indentation) pass through untouched.
fn wrap_line(line: &str, width: usize, out: &mut Vec<String>) {
    if line.chars().count() <= width {
        out.push(line.to_string());
        return;
    }
    let mut cur = String::new();
    for word in line.split_whitespace() {
        if !cur.is_empty() && cur.chars().count() + 1 + word.chars().count() > width {
            out.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
}

/// A bordered popup of text rows with its top-left corner at (x, y).
fn draw_text_popup(
    out: &mut impl Write,
    x: u16,
    y: u16,
    inner_w: usize,
    rows: &[String],
) -> std::io::Result<()> {
    let theme = crate::theme::current();
    queue!(
        out,
        cursor::MoveTo(x, y),
        SetBackgroundColor(theme.popup_bg),
        SetForegroundColor(theme.border),
        Print(format!("╭{}╮", "─".repeat(inner_w + 2)))
    )?;
    for (i, row) in rows.iter().enumerate() {
        let line: String = row.chars().take(inner_w).collect();
        queue!(
            out,
            cursor::MoveTo(x, y + 1 + i as u16),
            SetForegroundColor(theme.border),
            Print("│ "),
            SetForegroundColor(theme.fg.unwrap_or(Color::Reset)),
            Print(format!("{line:<inner_w$}")),
            SetForegroundColor(theme.border),
            Print(" │")
        )?;
    }
    queue!(
        out,
        cursor::MoveTo(x, y + 1 + rows.len() as u16),
        SetForegroundColor(theme.border),
        Print(format!("╰{}╯", "─".repeat(inner_w + 2))),
        ResetColor
    )?;
    Ok(())
}

/// The hover docs popup (K): signature, description, and examples from the
/// language server, wrapped and scrollable with j/k.
fn render_hover(editor: &Editor, out: &mut impl Write) -> std::io::Result<()> {
    let Some((lines, scroll)) = &editor.hover else {
        return Ok(());
    };
    let Some((cx, cy)) = editor.screen_cursor() else {
        return Ok(());
    };
    let text_w = lines
        .iter()
        .map(|l| l.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(24, 76)
        .min(editor.size.0.saturating_sub(4) as usize);

    let mut rows = Vec::new();
    for line in lines {
        wrap_line(line, text_w, &mut rows);
    }
    let h = rows.len().min(14);
    let start = (*scroll).min(rows.len().saturating_sub(h));
    let rows = &rows[start..start + h];

    let w = (text_w + 4) as u16;
    // Above the cursor when there is room — the code under discussion stays
    // visible — otherwise below.
    let box_h = h as u16 + 2;
    let top = if cy >= box_h {
        cy - box_h
    } else {
        (cy + 1).min(editor.size.1.saturating_sub(box_h))
    };
    let x = cx.min(editor.size.0.saturating_sub(w));
    draw_text_popup(out, x, top, text_w, rows)
}

/// Signature help while typing a call's arguments: the signature in a
/// one-line box above the cursor, the parameter being typed picked out.
fn render_signature(editor: &Editor, out: &mut impl Write) -> std::io::Result<()> {
    let Some((label, active)) = &editor.signature else {
        return Ok(());
    };
    if editor.mode != Mode::Insert {
        return Ok(());
    }
    let Some((cx, cy)) = editor.screen_cursor() else {
        return Ok(());
    };
    let max_w = (editor.size.0 as usize).saturating_sub(4).min(100);
    if max_w < 8 {
        return Ok(());
    }
    // Too long for the screen: keep the active parameter in view.
    let chars: Vec<char> = label.chars().collect();
    let (mut from, mut to) = (0, chars.len());
    if chars.len() > max_w {
        let focus = active.map_or(0, |(s, _)| s);
        from = focus.saturating_sub(max_w / 3).min(chars.len() - max_w);
        to = from + max_w;
    }
    let inner = to - from;
    let w = inner as u16 + 4;
    // Above the cursor, where the completion menu isn't.
    let y = if cy >= 3 { cy - 3 } else { cy + 1 };
    let x = cx.min(editor.size.0.saturating_sub(w));
    let theme = crate::theme::current();
    let fg = theme.fg.unwrap_or(Color::Reset);
    queue!(
        out,
        cursor::MoveTo(x, y),
        SetBackgroundColor(theme.popup_bg),
        SetForegroundColor(theme.border),
        Print(format!("╭{}╮", "─".repeat(inner + 2))),
        cursor::MoveTo(x, y + 1),
        Print("│ ")
    )?;
    for (i, c) in chars[from..to].iter().enumerate() {
        let hot = active.is_some_and(|(s, e)| from + i >= s && from + i < e);
        if hot {
            queue!(
                out,
                SetForegroundColor(theme.gutter_cursor),
                SetAttribute(Attribute::Bold),
                SetAttribute(Attribute::Underlined),
                Print(c),
                SetAttribute(Attribute::NoUnderline),
                SetAttribute(Attribute::NormalIntensity)
            )?;
        } else {
            queue!(out, SetForegroundColor(fg), Print(c))?;
        }
    }
    queue!(
        out,
        SetForegroundColor(theme.border),
        Print(" │"),
        cursor::MoveTo(x, y + 2),
        Print(format!("╰{}╯", "─".repeat(inner + 2))),
        ResetColor
    )
}

/// The bottom line: status messages and the cursor line's diagnostic. The
/// `:` and `/` prompts live in the floating popup, not here.
fn render_command_line(editor: &Editor, out: &mut impl Write) -> std::io::Result<()> {
    let row = editor.size.1.saturating_sub(1);
    let width = editor.size.0 as usize;

    let mut content = editor.status.clone();
    // With nothing else to say, surface the diagnostic under the cursor.
    if content.is_empty() {
        let doc = editor.doc();
        if let Some(d) = doc
            .path
            .as_ref()
            .and_then(|p| p.canonicalize().ok())
            .and_then(|p| editor.diagnostics.get(&p))
            .and_then(|v| {
                v.iter()
                    .filter(|d| d.line == doc.cursor_line())
                    .min_by_key(|d| d.rank())
            })
        {
            content = format!("● {}", d.message);
            if let Some(note) = d.notes().next() {
                content.push_str(&format!("  ➜ {note}"));
            }
        }
    }
    // This is the terminal's last row: anything that runs past its edge, or
    // a newline in it, scrolls the whole screen and leaves the cursor drawn
    // rows away from its text. So cut by columns, not chars, and flatten.
    let mut used = 0;
    let content: String = content
        .chars()
        .map(flat)
        .take_while(|&c| {
            used += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
            used <= width
        })
        .collect();
    let pad = width.saturating_sub(display_width(&content));
    let theme = crate::theme::current();

    queue!(
        out,
        cursor::MoveTo(0, row),
        ResetColor,
        SetBackgroundColor(theme.bg.unwrap_or(Color::Reset)),
        SetForegroundColor(theme.fg.unwrap_or(Color::Reset)),
        Print(content),
        Print(" ".repeat(pad)),
        ResetColor
    )
}

/// Server text drawn on one row. A newline or tab in it moves the terminal's
/// own cursor mid-frame — rust-analyzer's "consider importing" notes end in
/// `\n\n` — so it goes in as a space.
fn flat(c: char) -> char {
    if c.is_control() {
        ' '
    } else {
        c
    }
}

/// Nerd Font glyph for a tree row. Needs a Nerd Font in the terminal
/// (`icons = false` in crow.toml otherwise).
/// Nerd Font icon and filetype color for a tree entry, nvim-tree-style.
fn file_icon(name: &str, is_dir: bool, expanded: bool) -> (&'static str, Color) {
    const fn rgb(r: u8, g: u8, b: u8) -> Color {
        Color::Rgb { r, g, b }
    }
    if is_dir {
        let icon = if expanded { "\u{f07c}" } else { "\u{f07b}" }; // open/closed folder
        return (icon, rgb(122, 162, 247));
    }
    match name.rsplit('.').next().unwrap_or("") {
        "rs" => ("\u{e7a8}", rgb(222, 165, 132)),
        "toml" => ("\u{e615}", rgb(228, 104, 118)),
        "md" => ("\u{f48a}", rgb(130, 170, 255)),
        "json" => ("\u{e60b}", rgb(224, 175, 104)),
        "sh" | "bash" | "zsh" => ("\u{f489}", rgb(158, 206, 106)),
        "py" => ("\u{e73c}", rgb(224, 175, 104)),
        "js" | "jsx" | "mjs" => ("\u{e74e}", rgb(224, 175, 104)),
        "ts" | "tsx" => ("\u{e628}", rgb(86, 156, 214)),
        "c" | "h" => ("\u{e61e}", rgb(86, 156, 214)),
        "cc" | "cpp" | "hpp" => ("\u{e61d}", rgb(86, 156, 214)),
        "go" => ("\u{e626}", rgb(86, 192, 230)),
        "oxi" => ("\u{f121}", rgb(158, 206, 106)),
        "html" => ("\u{e736}", rgb(225, 140, 84)),
        "css" => ("\u{e749}", rgb(86, 156, 214)),
        "yml" | "yaml" => ("\u{e615}", rgb(187, 154, 247)),
        "lock" => ("\u{f023}", rgb(150, 150, 150)),
        "txt" => ("\u{f15c}", rgb(160, 170, 190)),
        _ => ("\u{f15b}", rgb(160, 170, 190)), // generic file
    }
}

/// A rounded, bordered one-line popup with its title in the top border —
/// the NvCrow-style floating bar.
fn draw_popup(
    out: &mut impl Write,
    x: u16,
    y: u16,
    w: u16,
    title: &str,
    content: &str,
) -> std::io::Result<()> {
    let inner = (w as usize).saturating_sub(2);
    let theme = crate::theme::current();
    let content: String = content.chars().take(inner).collect();
    queue!(
        out,
        cursor::MoveTo(x, y),
        ResetColor,
        SetBackgroundColor(theme.popup_bg),
        SetForegroundColor(theme.border),
        Print(format!("╭{title:─^inner$}╮")),
        cursor::MoveTo(x, y + 1),
        Print("│"),
        SetForegroundColor(theme.fg.unwrap_or(Color::Reset)),
        Print(format!("{content:<inner$}")),
        SetForegroundColor(theme.border),
        Print("│"),
        cursor::MoveTo(x, y + 2),
        Print(format!("╰{}╯", "─".repeat(inner))),
        ResetColor
    )
}

/// The `:` and `/` prompts as a floating popup.
fn render_prompt_popup(editor: &Editor, out: &mut impl Write) -> std::io::Result<()> {
    let title = match (editor.mode, editor.select_prompt) {
        (Mode::Command, _) => " Command ",
        (Mode::Search, Some(crate::editor::SelectPrompt::Split)) => " Split selections on ",
        (Mode::Search, Some(crate::editor::SelectPrompt::Keep)) => " Keep selections matching ",
        (Mode::Search, Some(crate::editor::SelectPrompt::Remove)) => " Remove selections matching ",
        (Mode::Search, None) if editor.search_select => " Select ",
        (Mode::Search, None) => " Search ",
        _ => return Ok(()),
    };
    let (x, y, w) = editor.prompt_rect();
    let prefix = if editor.mode == Mode::Command {
        ':'
    } else {
        '/'
    };
    draw_popup(
        out,
        x,
        y,
        w,
        title,
        &format!(" {prefix}{}", editor.command_line),
    )?;

    // Fuzzy command suggestions extend the prompt's box; Tab/arrows highlight.
    if editor.mode == Mode::Command {
        let suggestions = editor.command_suggestions();
        if !suggestions.is_empty() {
            let rows: Vec<String> = suggestions
                .iter()
                .map(|name| {
                    let doc = crate::commands::find(name).map(|c| c.doc).unwrap_or("");
                    format!(" {name:<18} {doc}")
                })
                .collect();
            draw_box_list(out, x, y + 2, w, &rows, editor.command_suggest)?;
        }
    }
    Ok(())
}

/// Rows continuing an open `draw_popup` box: a `├─┤` separator (drawn over
/// the popup's bottom border at `y`), walled rows with the selected one
/// reversed, and the closing `╰─╯`.
fn draw_box_list(
    out: &mut impl Write,
    x: u16,
    y: u16,
    w: u16,
    rows: &[String],
    selected: Option<usize>,
) -> std::io::Result<()> {
    let inner = (w as usize).saturating_sub(2);
    let theme = crate::theme::current();
    queue!(
        out,
        cursor::MoveTo(x, y),
        SetBackgroundColor(theme.popup_bg),
        SetForegroundColor(theme.border),
        Print(format!("├{}┤", "─".repeat(inner)))
    )?;
    for (i, row) in rows.iter().enumerate() {
        let line: String = row.chars().take(inner).collect();
        queue!(
            out,
            cursor::MoveTo(x, y + 1 + i as u16),
            SetForegroundColor(theme.border),
            Print("│"),
            SetForegroundColor(theme.fg.unwrap_or(Color::Reset))
        )?;
        if selected == Some(i) {
            queue!(
                out,
                SetAttribute(Attribute::Reverse),
                Print(format!("{line:<inner$}")),
                SetAttribute(Attribute::Reset),
                SetBackgroundColor(theme.popup_bg)
            )?;
        } else {
            queue!(out, Print(format!("{line:<inner$}")))?;
        }
        queue!(out, SetForegroundColor(theme.border), Print("│"))?;
    }
    queue!(
        out,
        cursor::MoveTo(x, y + 1 + rows.len() as u16),
        Print(format!("╰{}╯", "─".repeat(inner))),
        ResetColor
    )
}

/// The tree's create/delete prompts, in the same popup style.
fn render_tree_prompt(editor: &Editor, out: &mut impl Write) -> std::io::Result<()> {
    let Some(input) = &editor.tree_input else {
        return Ok(());
    };
    let (x, y, w) = editor.prompt_rect();
    match input {
        crate::editor::TreeInput::Create { dir, name } => {
            let where_ = dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| dir.to_string_lossy().into_owned());
            draw_popup(
                out,
                x,
                y,
                w,
                &format!(" New in {where_}/ "),
                &format!(" {name}"),
            )
        }
        crate::editor::TreeInput::Rename { name, .. } => {
            draw_popup(out, x, y, w, " Rename ", &format!(" {name}"))
        }
        crate::editor::TreeInput::Delete { path } => {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let kind = if path.is_dir() {
                "directory and contents"
            } else {
                "file"
            };
            draw_popup(
                out,
                x,
                y,
                w,
                " Delete ",
                &format!(" delete {kind} {name:?}? (y/n)"),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ropey::Rope;

    fn doc(path: &str, text: &str) -> crate::document::Document {
        let mut d = crate::document::Document::empty();
        d.text = Rope::from_str(text);
        d.path = Some(path.into());
        d.refresh_syntax();
        d.settle_syntax();
        d
    }

    #[test]
    fn a_blank_line_takes_the_lesser_indent_of_its_neighbours() {
        let d = doc("a.txt", "a\n        b\n\n    c\n");
        assert_eq!(indent_cols(&d, 1), 8);
        assert_eq!(indent_cols(&d, 2), 4);
        assert_eq!(indent_cols(&d, 0), 0);
    }

    #[test]
    fn indent_guides_reach_the_screen() {
        let mut editor = crate::editor::tests::editor_with("fn main() {\n    x();\n}\n");
        let mut out = Vec::new();
        render(&editor, &mut out).unwrap();
        assert!(String::from_utf8_lossy(&out).contains('│'));
        editor.doc_mut().text = ropey::Rope::from_str("flat\n");
        let mut out = Vec::new();
        render(&editor, &mut out).unwrap();
        assert!(
            !String::from_utf8_lossy(&out).contains('│'),
            "no indent, no guide"
        );
    }

    /// What the terminal shows for a frame of `editor`.
    fn screen(editor: &Editor) -> crate::vt::Screen {
        crossterm::style::force_color_output(true); // whatever NO_COLOR says
        let mut out = Vec::new();
        render(editor, &mut out).unwrap();
        let mut s = crate::vt::Screen::new(editor.size.0 as usize, editor.size.1 as usize);
        s.feed(&out, &mut Vec::new());
        s
    }

    fn col(c: Color) -> crate::vt::Col {
        match c {
            Color::Rgb { r, g, b } => crate::vt::Col::Rgb(r, g, b),
            _ => crate::vt::Col::Default,
        }
    }

    #[test]
    fn the_cursor_line_is_tinted_edge_to_edge() {
        let _guard = crate::theme::TEST_LOCK.lock().unwrap();
        for name in ["tokyonight", "gruvbox"] {
            crate::theme::set(name);
            let theme = crate::theme::current();
            let (bg, tint) = (col(theme.bg.unwrap()), col(theme.line_bg.unwrap()));
            // Line 2 is indented, for its guide, and wraps onto a second row.
            let long = format!("one\n    {}\nthree\n", "word ".repeat(20));
            let mut editor = crate::editor::tests::editor_with(&long);
            crate::editor::tests::press(&mut editor, "j");
            let s = screen(&editor);
            for (row, want) in [(0, bg), (1, tint), (2, tint), (3, bg)] {
                assert!(
                    s.row(0, row).iter().all(|c| c.bg == want),
                    "{name}: row {row}"
                );
            }
            // Its number is bold in the accent color; the rest are neither,
            // and none of the boldness leaks into the text.
            let (one, two) = (s.row(0, 0), s.row(0, 1));
            assert_eq!((one[2].ch, one[2].fg), ('1', col(theme.line_number)));
            assert_eq!(one[2].attrs & crate::vt::BOLD, 0);
            assert_eq!((two[2].ch, two[2].fg), ('2', col(theme.gutter_cursor)));
            assert_ne!(two[2].attrs & crate::vt::BOLD, 0);
            assert_eq!(two[8].ch, 'w');
            assert_eq!(two[8].attrs & crate::vt::BOLD, 0);

            // A selection shows over the tint, which resumes after it.
            crate::editor::tests::press(&mut editor, "0 w w");
            let s = screen(&editor);
            let bgs: Vec<_> = s.row(0, 1).iter().map(|c| c.bg).collect();
            assert!(bgs.contains(&col(theme.selection)), "{name}");
            assert_eq!(*bgs.last().unwrap(), tint, "{name}");
        }
        crate::theme::set("default");
    }

    #[test]
    fn only_the_focused_window_tints_its_cursor_line() {
        let _guard = crate::theme::TEST_LOCK.lock().unwrap();
        crate::theme::set("tokyonight");
        let mut editor = crate::editor::tests::editor_with("one\ntwo\n");
        editor.split_window(true);
        let tint = col(crate::theme::current().line_bg.unwrap());
        let s = screen(&editor);
        for (id, (x, y, w, _)) in editor.window_rects().0 {
            let cells = &s.row(0, y as usize)[x as usize..(x + w) as usize];
            let focused = id == editor.focused;
            assert!(cells.iter().all(|c| (c.bg == tint) == focused), "{id}");
        }
        crate::theme::set("default");
    }

    #[test]
    fn terminal_colored_themes_keep_the_terminals_background() {
        let _guard = crate::theme::TEST_LOCK.lock().unwrap();
        for name in ["default", "mono"] {
            crate::theme::set(name);
            let s = screen(&crate::editor::tests::editor_with("one\ntwo\n"));
            let row = s.row(0, 0);
            assert!(row[4..]
                .iter()
                .skip(1)
                .all(|c| c.bg == crate::vt::Col::Default));
            assert_ne!(row[2].attrs & crate::vt::BOLD, 0, "{name}");
            assert_eq!(s.row(0, 1)[2].attrs & crate::vt::BOLD, 0, "{name}");
        }
        crate::theme::set("default");
    }

    /// What rust-analyzer really sends for a missing import. Its newlines,
    /// printed raw on the last row, scrolled the screen out from under the
    /// cursor whenever the cursor sat on that line.
    #[test]
    fn a_diagnostic_with_newlines_never_reaches_the_terminal_raw() {
        let file = std::env::temp_dir().join(format!("crow-diag-nl-{}.rs", std::process::id()));
        std::fs::write(&file, "let m: HashMap<i32, i32>;\n").unwrap();
        let mut editor = crate::editor::tests::editor_with("let m: HashMap<i32, i32>;\n");
        editor.doc_mut().path = Some(file.clone());
        editor.diagnostics.insert(
            file.canonicalize().unwrap(),
            vec![crate::lsp::Diagnostic {
                line: 0,
                col: 7,
                severity: 1,
                message: "cannot find type `HashMap` in this scope".into(),
                raw: serde_json::json!({"relatedInformation": [{"message":
                    "consider importing this struct: `use std::collections::HashMap;\n\n`"}]}),
            }],
        );
        // Wide enough that the note fits on the bottom row and the inline text.
        editor.size = (200, 24);
        let mut out = Vec::new();
        render(&editor, &mut out).unwrap();
        let _ = std::fs::remove_file(&file);
        let frame = String::from_utf8_lossy(&out);
        assert!(frame.contains("use std::collections::HashMap;"));
        assert!(!frame.contains('\n'), "a raw newline scrolls the terminal");
    }

    fn plain(line: RopeSlice, view_col: usize, width: usize) -> String {
        let len = position::line_len_without_newline(line);
        styled_visible(line, 0..len, len, true, view_col, width, |_| {
            (ST_NONE, None, 0)
        })
        .into_iter()
        .map(|(_, s)| s)
        .collect()
    }

    #[test]
    fn horizontal_scroll_drops_text_left_of_the_viewport() {
        let rope = Rope::from_str("abcdefghij");
        assert_eq!(plain(rope.line(0), 3, 4), "defg");
    }

    #[test]
    fn tabs_render_as_spaces() {
        let rope = Rope::from_str("\tx");
        assert_eq!(plain(rope.line(0), 0, 10), "    x");
    }

    #[test]
    fn wide_char_split_by_the_edge_becomes_a_space() {
        // The viewport ends mid-character, so a space is drawn instead of half
        // of a double-width glyph.
        let rope = Rope::from_str("日本");
        assert_eq!(plain(rope.line(0), 0, 3), "日 ");
    }

    #[test]
    fn newline_is_not_rendered() {
        let rope = Rope::from_str("ab\ncd");
        assert_eq!(plain(rope.line(0), 0, 10), "ab");
    }

    #[test]
    fn styles_split_a_line_into_runs() {
        let rope = Rope::from_str("abcdef");
        // Select chars 2..4.
        let runs = styled_visible(rope.line(0), 0..6, 6, true, 0, 10, |i| {
            if (2..4).contains(&i) {
                (ST_SEL, None, 0)
            } else {
                (ST_NONE, None, 0)
            }
        });
        assert_eq!(
            runs,
            vec![
                ((ST_NONE, None, 0), "ab".to_string()),
                ((ST_SEL, None, 0), "cd".to_string()),
                ((ST_NONE, None, 0), "ef".to_string()),
            ]
        );
    }

    #[test]
    fn one_grapheme_is_rendered_as_one_styled_run() {
        let rope = Rope::from_str("👨\u{200d}👩\u{200d}👧x");
        let runs = styled_visible(rope.line(0), 0..6, 6, true, 0, 10, |i| {
            if i == 0 {
                (ST_SEL, None, 0)
            } else {
                (ST_NONE, None, 0)
            }
        });
        assert_eq!(
            runs,
            vec![
                ((ST_SEL, None, 0), "👨\u{200d}👩\u{200d}👧".to_string()),
                ((ST_NONE, None, 0), "x".to_string()),
            ]
        );
    }

    #[test]
    fn styled_newline_shows_as_one_column() {
        let rope = Rope::from_str("ab\ncd");
        // The whole line plus its newline is selected.
        let runs = styled_visible(rope.line(0), 0..2, 2, true, 0, 10, |_| (ST_SEL, None, 0));
        assert_eq!(runs, vec![((ST_SEL, None, 0), "ab ".to_string())]);
    }
}

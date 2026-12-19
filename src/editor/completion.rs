//! The completion menu: navigation, accepting, and resolving docs.

use super::*;

impl Editor {
    // ---- completion --------------------------------------------------------

    /// Handle a key while the completion menu is open. Returns true if the
    /// key was consumed.
    pub(crate) fn handle_completion_key(&mut self, key: Key) -> bool {
        let consumed = self.completion_key_inner(key);
        if consumed {
            self.maybe_resolve_completion();
            // A key that typed a character replays as itself. One that moved
            // the highlight or accepted means nothing on replay without the
            // same menu: it comes out of the recording, and an accept is
            // recorded as the text it put in (see `completion_accept`).
            let typed = matches!(key.code, KeyCode::Char(c) if !key.ctrl && !key.alt
                && (c.is_alphanumeric() || c == '_' || c == '/'));
            if !typed {
                self.unrecord_last();
                if let Some(effect) = self.completion_effect.take() {
                    self.record_effect(effect);
                }
            }
        }
        consumed
    }

    pub(crate) fn completion_key_inner(&mut self, key: Key) -> bool {
        let Some(completion) = self.completion.as_mut() else {
            return false;
        };
        let next = |c: &mut Completion| {
            c.selected = (c.selected + 1) % c.items.len();
        };
        let prev = |c: &mut Completion| {
            c.selected = (c.selected + c.items.len() - 1) % c.items.len();
        };
        match key.code {
            KeyCode::Enter if !completion.navigated => {
                self.completion = None;
                false // the newline happens normally
            }
            KeyCode::Enter => {
                self.completion_accept();
                true
            }
            KeyCode::Esc => {
                self.completion = None;
                // Not consumed: one Esc both closes the menu and leaves
                // insert mode via the keymap, not two.
                false
            }
            // Tab steps into the list (first press selects the top item),
            // then Tab/S-Tab cycle; Enter accepts.
            KeyCode::Tab => {
                if completion.navigated {
                    next(completion);
                } else {
                    completion.navigated = true;
                }
                true
            }
            KeyCode::BackTab => {
                if completion.navigated {
                    prev(completion);
                } else {
                    completion.navigated = true;
                }
                true
            }
            KeyCode::Down => {
                completion.navigated = true;
                next(completion);
                true
            }
            KeyCode::Up => {
                completion.navigated = true;
                prev(completion);
                true
            }
            KeyCode::Char('n') if key.ctrl => {
                completion.navigated = true;
                next(completion);
                true
            }
            KeyCode::Char('p') if key.ctrl => {
                completion.navigated = true;
                prev(completion);
                true
            }
            KeyCode::Char('.' | ':') if !key.ctrl && !key.alt => {
                // Member access ends this menu; `insert_typed` sees the key
                // and asks the language server for the members.
                self.completion = None;
                false
            }
            KeyCode::Char('/') if !key.ctrl && !key.alt => {
                // A slash ends the current word; for paths it descends, so
                // start over and list the next directory.
                self.completion = None;
                self.doc_mut().insert_at_cursor("/");
                self.maybe_autocomplete();
                true
            }
            // Only identifier characters type through the menu. Anything
            // else — brackets, quotes, operators, space — ends the word, so
            // it falls to the catch-all below, which closes the menu and
            // lets `insert_typed` handle the key with autoclose intact.
            KeyCode::Char(c) if !key.ctrl && !key.alt && (c.is_alphanumeric() || c == '_') => {
                // Type through the menu: insert the char and narrow the list.
                let incomplete = completion.incomplete;
                self.doc_mut().insert_at_cursor(&c.to_string());
                self.narrow_completion();
                if incomplete
                    && self.lsp_completion_pending.is_none()
                    && self.current_server_command().is_some()
                {
                    self.lsp_completion_pending = Some("completion_typed");
                }
                true
            }
            _ => {
                // Anything else (backspace, arrows, escape sequences…) closes
                // the menu and is handled normally.
                self.completion = None;
                false
            }
        }
    }

    /// The highlighted completion has no docs yet: ask the server to
    /// resolve them, once. rust-analyzer and friends defer documentation to
    /// `completionItem/resolve` so the initial list stays fast.
    pub(crate) fn maybe_resolve_completion(&mut self) {
        let Some(c) = self.completion.as_ref() else {
            return;
        };
        if !c.navigated {
            return;
        }
        let Some(item) = c.items.get(c.selected) else {
            return;
        };
        if item.docs.is_some() || item.raw.is_null() {
            return;
        }
        let raw = item.raw.clone();
        let Some(lsp) = self.current_client() else {
            return;
        };
        lsp.resolve_completion(raw, false);
        // A placeholder, so cycling back over the item doesn't re-request;
        // the resolve response overwrites it.
        if let Some(c) = self.completion.as_mut() {
            c.items[c.selected].docs = Some(String::new());
        }
    }

    /// The rest of a menu item came in: its docs, and the edits it brings.
    pub(crate) fn completion_resolved(&mut self, item: serde_json::Value) {
        let Some(full) = lsp::Candidate::offered(item, "") else {
            return;
        };
        let waiting = self.completion.as_mut().and_then(|c| {
            c.items
                .iter_mut()
                .find(|i| i.label == full.label && !i.resolved && i.docs.as_deref() == Some(""))
        });
        if let Some(waiting) = waiting {
            waiting.docs = full.docs.or(waiting.docs.take());
            waiting.raw = full.raw;
            waiting.resolved = true;
        }
    }

    /// The `n` chars before the cursor.
    pub(crate) fn typed_text(&self, n: usize) -> String {
        let doc = self.doc();
        let from = doc.cursor.saturating_sub(n);
        doc.text.slice(from..doc.cursor).to_string()
    }

    /// One more character has been typed: keep the items that still match.
    fn narrow_completion(&mut self) {
        let Some(mut menu) = self.completion.take() else {
            return;
        };
        let mut last = (0, String::new());
        menu.items.retain_mut(|item| {
            item.typed += 1;
            if item.typed != last.0 {
                last = (item.typed, self.typed_text(item.typed).to_lowercase());
            }
            item.matches(&last.1)
        });
        menu.selected = 0;
        if !menu.items.is_empty() {
            self.completion = Some(menu);
        }
    }

    pub(crate) fn completion_accept(&mut self) {
        let Some(completion) = self.completion.take() else {
            return;
        };
        let Some(item) = completion.items.into_iter().nth(completion.selected) else {
            return;
        };
        let typed = self.typed_text(item.typed);
        let doc = self.doc();
        self.accepted = Some(Accepted {
            doc: self.current,
            before: doc.text.clone(),
            start: doc.cursor.saturating_sub(item.typed),
        });
        // ponytail: snippets expand at the primary cursor only, and `.` or a
        // macro replays the plain text without the tab stops.
        let plain = if item.snippet {
            crate::lsp::parse_snippet(&item.text).0
        } else {
            item.text.clone()
        };
        if item.snippet && self.doc().extra.is_empty() {
            let doc = self.doc_mut();
            let from = doc.cursor.saturating_sub(item.typed);
            doc.delete_range(from, doc.cursor);
            self.doc_mut().insert_snippet(&item.text);
            self.completion_effect = Some(Input::Complete(item.typed, plain));
            self.keep_selection = true;
            self.finish_accept(item);
            return;
        }
        let entered_dir = plain.ends_with('/');
        if let Some(suffix) = plain.strip_prefix(&typed) {
            // What was typed stands; append the rest at every cursor.
            self.doc_mut().insert_at_cursor(suffix);
            self.completion_effect = Some(Input::Complete(0, suffix.to_string()));
        } else {
            // It doesn't — `hashm` for `HashMap` — so it is replaced, at
            // every cursor that has typed the same.
            let doc = self.doc_mut();
            let mut ends: Vec<usize> = std::iter::once(doc.cursor)
                .chain(doc.extra.iter().map(|&(_, c)| c))
                .filter(|&end| {
                    end >= item.typed && doc.text.slice(end - item.typed..end) == typed.as_str()
                })
                .collect();
            ends.sort_unstable();
            ends.dedup();
            let tx = crate::transaction::Transaction::change(
                &doc.text,
                ends.iter()
                    .map(|&end| (end - item.typed, end, Some(plain.clone()))),
            );
            let cursor = tx.map_pos(doc.cursor, false);
            doc.apply(tx, cursor);
            self.completion_effect = Some(Input::Complete(item.typed, plain));
        }
        self.finish_accept(item);
        // Accepting a directory rolls straight into listing its contents.
        if entered_dir {
            self.maybe_autocomplete();
        }
    }

    /// See to the edits an accepted item makes elsewhere: the ones it came
    /// with, or the ones the server has yet to work out.
    fn finish_accept(&mut self, item: lsp::Candidate) {
        match item.raw["additionalTextEdits"].as_array() {
            Some(edits) if !edits.is_empty() => self.apply_accepted(edits),
            _ if item.raw.is_null() || item.resolved => self.accepted = None,
            _ => {
                if let Some(lsp) = self.current_client() {
                    lsp.resolve_completion(item.raw, true);
                }
            }
        }
    }

    /// The identifier fragment just before the cursor.
    pub(crate) fn word_prefix(&self) -> String {
        let doc = self.doc();
        let (line, col) = doc.cursor_line_col();
        let slice = doc.line(line);
        let mut start = col;
        while start > 0 {
            let c = slice.char(start - 1);
            if c.is_alphanumeric() || c == '_' {
                start -= 1;
            } else {
                break;
            }
        }
        (start..col).map(|i| slice.char(i)).collect()
    }
}

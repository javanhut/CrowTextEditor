//! Language-server glue: syncing buffers, draining events, and the insert-mode
//! typing path that feeds completion requests.

use super::*;

/// The most completions worth keeping; past it, typing more asks again.
const MAX_COMPLETIONS: usize = 500;

impl Editor {
    // ---- lsp ---------------------------------------------------------------

    /// The configured server command for the current buffer, if any.
    pub(crate) fn current_server_command(&self) -> Option<String> {
        if self.doc().large {
            return None;
        }
        let path = self.doc().path.as_deref()?;
        server_for(&self.lsp_table, path).map(str::to_string)
    }

    /// True when a language server is up for the current buffer (status line).
    pub fn lsp_active(&self) -> bool {
        self.current_server_command()
            .is_some_and(|cmd| self.lsps.iter().any(|c| c.command() == cmd))
    }

    /// The running client that serves the current buffer's language.
    pub fn current_client(&mut self) -> Option<&mut lsp::Client> {
        let command = self.current_server_command()?;
        self.lsps.iter_mut().find(|c| c.command() == command)
    }

    /// Once typing has paused and the edit is synced, ask the server for the
    /// current buffer's inlay hints and semantic tokens — once per revision.
    fn request_decorations(&mut self) {
        if self.last_key_at.elapsed() < std::time::Duration::from_millis(120) {
            return;
        }
        let doc = self.doc();
        let (Some(path), revision) = (doc.path.clone(), doc.revision) else {
            return;
        };
        if doc.decorated == Some(revision) {
            return;
        }
        let lines = doc.text.len_lines();
        let Some(lsp) = self.current_client().filter(|c| c.can_decorate()) else {
            return;
        };
        lsp.request_decorations(&path, lines);
        self.doc_mut().decorated = Some(revision);
        self.decorations_for = Some((path, revision));
    }

    /// The buffer a hints or tokens answer is for: the one last asked about,
    /// if it hasn't changed since — an answer about older text would land
    /// in the wrong places.
    fn decorating(&mut self) -> Option<&mut Document> {
        let (path, revision) = self.decorations_for.clone()?;
        let idx = self.open_buffer(&path)?;
        let doc = &mut self.documents[idx];
        (doc.revision == revision).then_some(doc)
    }

    /// Shut every language server down (quit path).
    pub fn shutdown_lsps(&mut self) {
        for lsp in self.lsps.drain(..) {
            lsp.shutdown();
        }
    }

    /// Start every server over, on the next tick: the way out when one has
    /// crashed, or missed something that changed outside crow.
    pub(crate) fn restart_lsps(&mut self) {
        self.shutdown_lsps();
        self.lsp_failed.clear();
        self.diagnostics.clear();
        for doc in &mut self.documents {
            doc.decorated = None;
        }
    }

    /// Called from the main loop between keystrokes: keep the server in sync
    /// with edited buffers and apply anything it sent back.
    /// Drains language-server messages. Returns true when anything on screen
    /// may have changed, so the main loop knows a redraw is needed.
    pub fn lsp_tick(&mut self) -> bool {
        // Changes go over once typing pauses: most servers re-analyse on
        // every `didChange`, and one per keystroke only makes them busier.
        // A completion or signature request can't wait — the server has to
        // see the edit that prompted it first.
        if self.lsp_completion_pending.is_some()
            || self.lsp_signature_pending
            || self.last_key_at.elapsed() >= std::time::Duration::from_millis(120)
        {
            self.lsp_sync();
        }
        if std::mem::take(&mut self.lsp_signature_pending) {
            self.request_signature();
        }
        self.request_decorations();
        // After the sync, so an answer is about the text as it is now.
        if self.last_key_at.elapsed() >= std::time::Duration::from_millis(120) {
            for lsp in &mut self.lsps {
                lsp.pull_diagnostics();
            }
        }
        if let Some(tag) = self.lsp_completion_pending.take() {
            if self.mode == Mode::Insert {
                if let Some(path) = self.doc().path.clone() {
                    let (line, col) = self.doc().cursor_line_col();
                    let utf16_col = crate::position::char_to_utf16(self.doc().line(line), col);
                    if let Some(lsp) = self.current_client() {
                        lsp.request_position(
                            tag,
                            "textDocument/completion",
                            &path,
                            line,
                            utf16_col,
                        );
                    }
                }
            }
        }
        let mut events = Vec::new();
        let mut i = 0;
        while i < self.lsps.len() {
            events.extend(self.lsps[i].poll());
            if self.lsps[i].is_dead() {
                // The server exited (crashed, or was a broken shim): stop
                // syncing it and don't respawn every tick.
                let dead = self.lsps.remove(i);
                self.lsp_failed.insert(dead.command().to_string());
                // Dropping a Child neither kills nor reaps it; shutdown does.
                dead.shutdown();
            } else {
                i += 1;
            }
        }
        let changed = !events.is_empty();
        for event in events {
            match event {
                lsp::Event::Locations(what, locs) => self.show_locations(what, locs),
                lsp::Event::Hover(text) => self.open_hover(&text),
                lsp::Event::Status(text) => self.set_status(text),
                lsp::Event::Diagnostics(path, diags) => {
                    self.diagnostics.insert(path, diags);
                }
                lsp::Event::Completions(items, typed) => self.show_completions(items, typed),
                lsp::Event::CompletionResolved(item) => self.completion_resolved(item),
                lsp::Event::CompletionAccepted(item) => {
                    let edits = item["additionalTextEdits"].as_array();
                    self.apply_accepted(edits.map_or(&[], Vec::as_slice));
                }
                lsp::Event::ApplyEdit(edit) => {
                    let (n, refused) = self.apply_workspace_edit(&edit);
                    self.set_status(format!(
                        "{n} file{} changed{} — review, then :wa writes them",
                        if n == 1 { "" } else { "s" },
                        super::lsp_features::refused_note(refused)
                    ));
                }
                lsp::Event::CodeActions(actions) => self.show_code_actions(actions),
                lsp::Event::CodeActionResolved(action) => self.finish_code_action(action),
                lsp::Event::Signature(sig) => {
                    if self.mode == Mode::Insert {
                        self.signature = sig;
                    }
                }
                lsp::Event::Symbols(syms, workspace) => self.show_symbols(syms, workspace),
                lsp::Event::Formatting(edits) => self.finish_lsp_format(edits),
                lsp::Event::InlayHints(hints) => {
                    if let Some(doc) = self.decorating() {
                        doc.inlay_hints = hints
                            .into_iter()
                            .filter(|(line, ..)| *line < doc.text.len_lines())
                            .map(|(line, col, label)| {
                                let at = crate::position::utf16_to_char(doc.line(line), col);
                                (doc.line_start(line) + at, label)
                            })
                            .collect();
                        doc.inlay_hints.sort_by_key(|h| h.0);
                    }
                }
                lsp::Event::SemanticTokens(tokens) => {
                    if let Some(doc) = self.decorating() {
                        doc.semantic = tokens
                            .into_iter()
                            .filter(|(line, ..)| *line < doc.text.len_lines())
                            .map(|(line, start, len, group)| {
                                let slice = doc.line(line);
                                let from = crate::position::utf16_to_char(slice, start);
                                let to = crate::position::utf16_to_char(slice, start + len);
                                let base = doc.line_start(line);
                                (base + from, base + to, group)
                            })
                            .filter(|(from, to, _)| from < to)
                            .collect();
                    }
                }
                lsp::Event::RefreshDecorations => {
                    for doc in &mut self.documents {
                        doc.decorated = None;
                    }
                }
            }
        }
        changed
    }

    /// Open the hover docs popup — signature, description, examples — or
    /// fall back to the status line when the buffer isn't in normal mode.
    pub fn open_hover(&mut self, text: &str) {
        if self.mode != Mode::Normal {
            self.set_status(text.lines().next().unwrap_or("").to_string());
            return;
        }
        self.hover = Some((text.lines().map(str::to_string).collect(), 0));
    }

    /// `typed` marks the list crow asked for on its own while an identifier
    /// was being typed, rather than one the user asked for.
    pub(crate) fn show_completions(&mut self, result: serde_json::Value, typed: bool) {
        if self.mode != Mode::Insert {
            return; // the answer arrived after insert mode ended
        }
        let (offered, mut incomplete) = lsp::completion_items(result);
        let doc = self.doc();
        let (line, col) = doc.cursor_line_col();
        let word = self.word_prefix().chars().count();
        // What an item replaces, which is for the server to say: a CSS
        // property has hyphens in it. Nearly always the same for all.
        let typed_of = |item: &serde_json::Value| {
            lsp::completion_start(item)
                .filter(|start| start.0 == line)
                .map(|start| crate::position::utf16_to_char(doc.line(line), start.1))
                .filter(|&start| start <= col)
                .map_or(word, |start| col - start)
        };
        let mut last = (word, self.typed_text(word).to_lowercase());
        let mut items: Vec<lsp::Candidate> = Vec::new();
        for item in offered {
            let n = typed_of(&item);
            if n != last.0 {
                last = (n, self.typed_text(n).to_lowercase());
            }
            items.extend(lsp::Candidate::offered(item, &last.1));
        }
        lsp::sort_candidates(&mut items);
        if items.len() > MAX_COMPLETIONS {
            items.truncate(MAX_COMPLETIONS);
            incomplete = true;
        }
        if items.is_empty() {
            // An unasked-for list that no longer matches what has been typed
            // since must not close the popup that is up, nor say anything.
            if !typed {
                self.set_status("no completions");
                self.completion = None;
            }
            return;
        }
        // A fuller list for the menu already up: stay where the user was.
        let up = self.completion.as_ref().filter(|c| c.navigated);
        let selected = up
            .and_then(|c| c.items.get(c.selected))
            .and_then(|at| items.iter().position(|i| i.label == at.label))
            .unwrap_or(0);
        self.completion = Some(Completion {
            items,
            selected,
            // Asked for (C-space, or a `.`/`<`/`::` trigger): the list is the
            // point, so Enter accepts. Offered while typing: Enter stays
            // Enter and Tab accepts, like the buffer-word popup it replaced.
            navigated: !typed || up.is_some(),
            incomplete,
        });
        // Docs for the item highlighted on open, if the server defers them.
        self.maybe_resolve_completion();
    }

    /// One typed character in insert mode: bracket/quote pairs close
    /// themselves, retyping a closer steps over it, and identifier chars
    /// feed the intellisense popup.
    pub(crate) fn insert_typed(&mut self, c: char) {
        self.doc_mut().take_placeholder();
        // Signature help: `(` and `,` (or whatever the server says) ask for
        // it; the call's closing `)` puts it away. Decided up front, since
        // autoclose below returns early for exactly these characters. The
        // request itself waits for the tick that syncs this edit.
        if c == ')' {
            self.signature = None;
        } else if !self.replaying
            && self
                .current_client()
                .is_some_and(|lsp| lsp.triggers_signature(c))
        {
            self.lsp_signature_pending = true;
        }

        // The closer autoclose put on a line below is stepped onto as well.
        // What is blank before it goes, so the text ends up as if the typed
        // one had been kept and the automatic one had never been there.
        if crate::config::autoclose() && self.doc().extra.is_empty() {
            if let Some((from, to, closer)) = closer_below(self.doc_mut(), c) {
                let doc = self.doc_mut();
                doc.delete_range(from, to);
                doc.cursor = closer - (to - from) + 1;
                doc.auto_closers.retain(|&p| p + 1 != doc.cursor);
                doc.anchor = doc.cursor;
                return;
            }
        }

        // A closer typed on a whitespace-only line dedents it one level first.
        if matches!(c, ')' | ']' | '}') && self.doc().extra.is_empty() {
            let doc = self.doc();
            let (line, col) = doc.cursor_line_col();
            let slice = doc.line(line);
            if col > 0 && (0..col).all(|i| matches!(slice.char(i), ' ' | '\t')) {
                let take = if slice.char(col - 1) == '\t' {
                    1
                } else {
                    crate::config::tab_width().min(col)
                };
                let to = doc.cursor;
                self.doc_mut().delete_range(to - take, to);
            }
        }

        if crate::config::autoclose() {
            let doc = self.doc();
            let next = (doc.cursor < doc.text.len_chars()).then(|| doc.text.char(doc.cursor));
            let prev = (doc.cursor > 0).then(|| doc.text.char(doc.cursor - 1));

            // Retyping the closer that's already there steps over it — but
            // only when it is there for every cursor, or the ones without it
            // would skip whatever they are sitting on instead.
            let all_on_closer = next == Some(c)
                && doc
                    .extra
                    .iter()
                    .all(|&(_, cur)| doc.text.get_char(cur) == Some(c));
            if matches!(c, ')' | ']' | '}' | '"' | '\'') && all_on_closer {
                let doc = self.doc_mut();
                let len = doc.text.len_chars();
                // Typed over, it is the user's own.
                doc.auto_closers.retain(|&p| p != doc.cursor);
                doc.cursor = (doc.cursor + 1).min(len);
                doc.anchor = doc.cursor;
                for (a, cur) in &mut doc.extra {
                    *cur = (*cur + 1).min(len);
                    *a = *cur;
                }
                return;
            }

            // Openers bring their closer. The apostrophe is the one that
            // has to read the room: right after a word it is a contraction
            // (don't, can't…), not an opener. A double quote after a word
            // char is not — `x="`, `f(a,"` — so it always pairs.
            let close = match c {
                '(' => Some(')'),
                '[' => Some(']'),
                '{' => Some('}'),
                '"' => Some('"'),
                '\'' if !prev.is_some_and(|p| p.is_alphanumeric() || p == '_') => Some(c),
                _ => None,
            };
            if let Some(close) = close {
                let pair: String = [c, close].iter().collect();
                self.doc_mut().insert_at_cursor(&pair);
                // Every cursor steps back between its pair.
                let doc = self.doc_mut();
                doc.cursor = doc.cursor.saturating_sub(1);
                doc.anchor = doc.cursor;
                if doc.extra.is_empty() {
                    doc.auto_closers.push(doc.cursor);
                }
                for (a, cur) in &mut doc.extra {
                    *cur = cur.saturating_sub(1);
                    *a = *cur;
                }
                return;
            }
        }

        let prev = {
            let doc = self.doc();
            (doc.cursor > 0).then(|| doc.text.char(doc.cursor - 1))
        };
        self.doc_mut().insert_at_cursor(&c.to_string());
        if c.is_alphanumeric() || c == '_' || c == '/' {
            self.maybe_autocomplete();
            // With a server up, ask it as well: buffer words can only offer
            // what the file already says, so `println` is invisible until
            // something types it first. Its answer lands in the same popup a
            // tick later, filtered by whatever the prefix is by then.
            //
            // ponytail: one request per identifier keystroke, held to one in
            // flight by the single slot; a real debounce timer if a server
            // ever starts falling behind.
            if self.lsp_completion_pending.is_none()
                && !self.replaying
                && self.word_prefix().chars().count() >= 2
                && self.current_server_command().is_some()
            {
                self.lsp_completion_pending = Some("completion_typed");
            }
        }
        // Member access: `.` or a second `:` asks the server what's inside.
        // Deferred to `lsp_tick` so the request follows this edit's didChange.
        // A digit before the dot is a float literal, not member access.
        let member_dot = c == '.' && !prev.is_some_and(|p| p.is_ascii_digit());
        // Plus whatever else the server itself calls a trigger — `<` opens
        // Oxigen's type list, and nothing but the server knows that.
        let declared = c != '.'
            && self
                .current_client()
                .is_some_and(|lsp| lsp.triggers_completion(c));
        if (member_dot || declared || (c == ':' && prev == Some(':')))
            && self.current_server_command().is_some()
            && !self.replaying
        {
            self.completion = None;
            self.lsp_completion_pending = Some("completion");
        }
    }

    /// Intellisense while typing: once two identifier chars are down, offer
    /// matching words from every open buffer. Instant and offline; `C-space`
    /// still asks the language server for the smart list.
    pub(crate) fn maybe_autocomplete(&mut self) {
        // A replay types what was typed; menus would only get in its way.
        if self.completion.is_some() || self.replaying {
            return;
        }
        if let Some(completion) = self.path_completion() {
            self.completion = Some(completion);
            return;
        }
        let prefix = self.word_prefix();
        if prefix.chars().count() < 2 {
            return;
        }
        let items = self.buffer_words(&prefix);
        if !items.is_empty() {
            let typed = prefix.chars().count();
            self.completion = Some(Completion {
                items: items
                    .into_iter()
                    .map(|word| lsp::Candidate::plain(word, typed))
                    .collect(),
                selected: 0,
                navigated: false,
                incomplete: true, // a server, if there is one, knows more
            });
        }
    }

    /// Words from all open buffers matching `prefix`, excluding the prefix
    /// itself. ponytail: a full scan per popup; a word index maintained on
    /// edit when huge buffers itch.
    pub(crate) fn buffer_words(&self, prefix: &str) -> Vec<String> {
        let lower = prefix.to_lowercase();
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for doc in &self.documents {
            let mut word = String::new();
            for c in doc.text.chars().chain(std::iter::once(' ')) {
                if c.is_alphanumeric() || c == '_' {
                    word.push(c);
                    continue;
                }
                if word.chars().count() >= 3
                    && word.to_lowercase().starts_with(&lower)
                    && word != prefix
                    && seen.insert(word.clone())
                {
                    out.push(word.clone());
                }
                word.clear();
            }
            if out.len() >= 50 {
                break;
            }
        }
        out.sort();
        out.truncate(50);
        out
    }

    /// Filesystem completion for a `./`, `../` or absolute path being typed.
    /// Returns None when the text before the cursor doesn't look like one.
    pub(crate) fn path_completion(&self) -> Option<Completion> {
        let doc = self.doc();
        let (line, col) = doc.cursor_line_col();
        let slice = doc.line(line);
        let mut start = col;
        while start > 0 {
            let c = slice.char(start - 1);
            if c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '~') {
                start -= 1;
            } else {
                break;
            }
        }
        let token: String = (start..col).map(|i| slice.char(i)).collect();
        // A bare "/" (division, say) doesn't count; "./", "../", "~/" and "/usr" do.
        let looks_like_path = token.starts_with("./")
            || token.starts_with("../")
            || token.starts_with("~/")
            || (token.starts_with('/') && token.len() > 1);
        if !looks_like_path {
            return None;
        }
        let (dir, prefix) = token.rsplit_once('/')?;
        let dir = match dir.strip_prefix('~') {
            Some(rest) => format!("{}{rest}", std::env::var("HOME").ok()?),
            None => dir.to_string(),
        };
        let lower = prefix.to_lowercase();
        let mut items: Vec<String> = std::fs::read_dir(format!("{dir}/"))
            .ok()?
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let mut name = entry.file_name().into_string().ok()?;
                // Hidden entries only once the prefix opts in with a dot.
                if name.starts_with('.') && !prefix.starts_with('.') {
                    return None;
                }
                if !name.to_lowercase().starts_with(&lower) || name == prefix {
                    return None;
                }
                if entry.file_type().ok()?.is_dir() {
                    name.push('/');
                }
                Some(name)
            })
            .collect();
        items.sort();
        items.truncate(50);
        let typed = prefix.chars().count();
        (!items.is_empty()).then(|| Completion {
            items: items
                .into_iter()
                .map(|name| lsp::Candidate::plain(name, typed))
                .collect(),
            selected: 0,
            navigated: false,
            incomplete: false,
        })
    }

    pub(crate) fn lsp_sync(&mut self) {
        // One client per distinct server command among the open files.
        let needed: Vec<(String, PathBuf)> = self
            .documents
            .iter()
            .filter(|d| !d.large)
            .filter_map(|d| d.path.as_deref())
            .filter_map(|p| Some((server_for(&self.lsp_table, p)?.to_string(), p.to_path_buf())))
            .collect();
        for (command, path) in needed {
            if self.lsps.iter().any(|c| c.command() == command)
                || self.lsp_failed.contains(&command)
            {
                continue;
            }
            // ponytail: one root per server, from the first file that needs
            // it; files from a second project share it.
            let root = project_root(&path);
            match lsp::Client::spawn(&root, &command) {
                Some(client) => self.lsps.push(client),
                None => {
                    let program = command.split_whitespace().next().unwrap_or("").to_string();
                    self.lsp_failed.insert(command.clone());
                    if !self.offer_install(&program) {
                        self.set_status(format!("could not start {command:?} — no LSP"));
                    }
                }
            }
        }
        // Sync every document to its own language's server — never another's
        // (taplo getting a .rs file marks it "excluded", and worse).
        for doc in &mut self.documents {
            let Some(path) = doc.path.clone().filter(|_| !doc.large) else {
                continue;
            };
            let Some(command) = server_for(&self.lsp_table, &path) else {
                continue;
            };
            let Some(lsp) = self.lsps.iter_mut().find(|c| c.command() == command) else {
                continue;
            };
            match lsp.synced.get(path.as_path()).copied() {
                None => {
                    lsp.did_open(&path, doc.text.to_string(), doc.revision);
                    doc.reset_lsp_log();
                }
                Some((_, revision)) if revision != doc.revision => {
                    // Just the edits when the server takes them and the log
                    // covers exactly what it hasn't seen; the whole text if not.
                    match doc.take_lsp_changes(revision).filter(|_| lsp.incremental()) {
                        Some(changes) => lsp.did_change_incremental(&path, changes, doc.revision),
                        None => lsp.did_change(&path, doc.text.to_string(), doc.revision),
                    }
                }
                Some(_) => {}
            }
        }
    }

    /// Jump to a position given as (path, line, UTF-16 column) — reusing an
    /// open buffer for the file when there is one.
    pub fn jump_to(&mut self, path: PathBuf, line: usize, utf16_col: usize) {
        let Some(idx) = self.buffer_for(&path) else {
            return;
        };
        let canon = path.canonicalize().unwrap_or_else(|_| path.clone());
        self.push_jump();
        crate::config::record_recent(&canon);
        self.leave_terminal_for_edit();
        self.current = idx;
        let doc = self.doc_mut();
        let line = line.min(doc.line_count().saturating_sub(1));
        let col = crate::position::utf16_to_char(doc.line(line), utf16_col);
        doc.cursor = doc.line_start(line) + col;
        doc.anchor = doc.cursor;
        doc.clamp_cursor(false);
        doc.goal_col = None;
    }

    /// Whether any buffer is owed a reparse.
    pub fn needs_reparse(&self) -> bool {
        self.documents.iter().any(Document::syntax_stale)
    }

    /// Whether nothing has been typed for `gap`.
    pub fn idle_for(&self, gap: std::time::Duration) -> bool {
        self.last_key_at.elapsed() >= gap
    }

    /// Parse the buffers that have no usable tree yet (just opened, or given a
    /// new path). A whole-file tree-sitter pass, tens of milliseconds on a big
    /// file, so the main loop holds it until typing pauses. Ordinary edits
    /// reparse incrementally as they are applied and never wait for this.
    pub fn settle(&mut self) {
        for doc in &mut self.documents {
            doc.settle_syntax();
        }
    }
}

/// The bracket `c` that is the next thing below the cursor and already closes
/// the block the cursor is in, and the blank stretch to take out to reach it.
///
/// On a blank line any such bracket will do: the text comes out as typed.
/// After code the bracket has to move up to the cursor, so only one that crow
/// itself put there does, and not into a comment or a string.
///
/// That the two brackets pair up is not enough: with a closer missing, the
/// inner block pairs with the outer one's. Their lines being indented alike
/// is what tells a finished block from one still waiting for its closer.
fn closer_below(doc: &mut Document, c: char) -> Option<(usize, usize, usize)> {
    if !matches!(c, ')' | ']' | '}') {
        return None;
    }
    let blank = doc
        .text
        .chars_at(doc.cursor)
        .take_while(|ch| ch.is_whitespace())
        .count();
    let closer = doc.cursor + blank;
    if doc.text.get_char(closer) != Some(c) {
        return None;
    }
    let opener = crate::position::matching_bracket(doc.text.slice(..), closer)?;
    let indent = |pos| commands::indent_of(doc, doc.text.char_to_line(pos));
    if indent(opener) != indent(closer) {
        return None;
    }
    let line = doc.cursor_line();
    if doc.line(line).chars().all(char::is_whitespace) {
        let to = doc.line_start(doc.text.char_to_line(closer));
        return Some((doc.line_start(line), to, closer));
    }
    let own = doc.auto_closers.contains(&closer);
    (own && in_code(doc, closer)).then_some((doc.cursor, closer, closer))
}

/// The cursor is in the code of the block that `closer` ends, and not in a
/// comment or a string there. Counts as no when that can't be told: crow has
/// no grammar for the language, or the block doesn't parse, as with a comment
/// or a string still to be ended.
fn in_code(doc: &mut Document, closer: usize) -> bool {
    doc.settle_syntax();
    let cursor = doc.text.char_to_byte(doc.cursor);
    let before = doc.text.char_to_byte(doc.cursor.saturating_sub(1));
    let closer = doc.text.char_to_byte(closer);
    let Some(tree) = doc.syntax.as_ref().and_then(|s| s.tree.as_ref()) else {
        return false;
    };
    let root = tree.root_node();
    let block = root
        .descendant_for_byte_range(closer, closer + 1)
        .filter(|n| n.start_byte() == closer && n.end_byte() == closer + 1)
        .and_then(|n| n.parent());
    if block.is_none_or(|b| b.has_error() || b.start_byte() > before) {
        return false;
    }
    let mut node = root.descendant_for_byte_range(before, before);
    while let Some(n) = node {
        let kind = n.kind();
        if kind.contains("comment") || (kind.contains("string") && n.end_byte() > cursor) {
            return false;
        }
        node = n.parent();
    }
    true
}

/// The project a file belongs to: the nearest directory above it holding a
/// project marker, else the launch directory. Servers index from here, so
/// starting crow outside the project still finds its definitions.
pub(super) fn project_root(file: &Path) -> PathBuf {
    const MARKERS: &[&str] = &[
        "Cargo.toml",
        "go.mod",
        "package.json",
        "pyproject.toml",
        "setup.py",
        "compile_commands.json",
        ".git",
    ];
    let file = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    file.ancestors()
        .skip(1)
        .find(|dir| MARKERS.iter().any(|m| dir.join(m).exists()))
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
}

#[cfg(test)]
mod pull_tests {
    use crate::editor::{tests::press, Editor};
    use std::time::{Duration, Instant};

    /// Reports an error while the text says `nope`, and only when asked.
    const SERVER: &str = r#"
reply() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
bad=
while IFS= read -r line; do
  case $line in Content-Length:*) ;; *) continue ;; esac
  n=$(printf %s "${line#*:}" | tr -cd 0-9)
  IFS= read -r line
  body=$(dd bs=1 count="$n" 2>/dev/null)
  id=$(printf %s "$body" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case $body in
    *'"method":"initialize"'*)
      reply '{"id":'"$id"',"result":{"capabilities":{"textDocumentSync":1,"diagnosticProvider":{}}}}' ;;
    *'"method":"textDocument/did'*)
      case $body in
        *nope*) bad='{"range":{"start":{"line":0,"character":0}},"severity":1,"message":"no nope"}' ;;
        *) bad= ;;
      esac ;;
    *'"method":"textDocument/diagnostic"'*)
      reply '{"id":'"$id"',"result":{"kind":"full","items":['"$bad"']}}' ;;
    *'"method":"exit"'*) exit ;;
  esac
done
"#;

    #[test]
    fn errors_a_server_must_be_asked_for_follow_the_text() {
        let dir = std::env::temp_dir().join(format!("crow-pull-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (script, file) = (dir.join("server.sh"), dir.join("a.pulltest"));
        std::fs::write(&script, SERVER).unwrap();
        std::fs::write(&file, "nope\n").unwrap();
        let config = crate::config::Config {
            lsp: vec![("pulltest".into(), format!("sh {}", script.display()))],
            ..Default::default()
        };
        let mut editor = Editor::new(vec![file.clone()], (80, 24), &config).unwrap();
        let key = file.canonicalize().unwrap();
        let mut wait_for = |keys: &str, want: usize| {
            press(&mut editor, keys);
            editor.last_key_at = Instant::now() - Duration::from_secs(1); // a pause
            let deadline = Instant::now() + Duration::from_secs(20);
            while editor.diagnostics.get(&key).map(Vec::len) != Some(want) {
                assert!(Instant::now() < deadline, "{keys:?}: never {want} errors");
                editor.lsp_tick();
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait_for("", 1);
        wait_for("dd", 0);
        wait_for("u", 1);
        editor.shutdown_lsps();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod root_tests {
    #[test]
    fn project_root_is_the_nearest_marked_ancestor() {
        let top = std::env::temp_dir().join("crow-root-test");
        let proj = top.join("a/proj");
        std::fs::create_dir_all(proj.join("src/deep")).unwrap();
        std::fs::write(proj.join("Cargo.toml"), "").unwrap();
        let file = proj.join("src/deep/x.rs");
        std::fs::write(&file, "").unwrap();
        assert_eq!(super::project_root(&file), proj.canonicalize().unwrap());
    }
}

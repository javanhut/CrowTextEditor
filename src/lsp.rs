//! A minimal Language Server Protocol client.
//!
//! No async runtime: the server is a child process, one thread reads its
//! stdout and forwards parsed messages over a channel, and the main loop
//! drains the channel between keystrokes. The editor never blocks on the
//! server — a slow or wedged server just means results arrive later.
//!
//! Edits go over incrementally when the server supports it (almost all do):
//! `Document` logs every transaction as LSP change events, so a keystroke in
//! a big file costs a few bytes on the pipe instead of the whole buffer.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

pub struct Diagnostic {
    pub line: usize,
    /// Start column, in UTF-16 code units (the LSP's metric).
    pub col: usize,
    /// 1 error, 2 warning, 3 info, 4 hint.
    pub severity: u8,
    pub message: String,
    /// The diagnostic as the server sent it: code actions want it back.
    pub raw: Value,
}

impl Diagnostic {
    /// What the server attached beyond the headline: the labels on other
    /// spans and, from a compiler, its `help:` suggestions.
    pub fn notes(&self) -> impl Iterator<Item = &str> {
        self.raw["relatedInformation"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r["message"].as_str())
            // rust-analyzer's back-pointer from a help to the error it is for.
            .filter(|m| *m != "original diagnostic")
    }

    /// rust-analyzer publishes each compiler `help:` a second time, as a hint
    /// of its own pointing back at the error it belongs to.
    pub fn is_echo(&self) -> bool {
        self.raw["relatedInformation"]
            .as_array()
            .is_some_and(|r| r.iter().any(|r| r["message"] == "original diagnostic"))
    }

    /// How much a line wants this one shown, least first: the worst
    /// severity, and among equals the one that comes with a suggestion.
    pub fn rank(&self) -> (u8, bool) {
        (self.severity, self.notes().next().is_none())
    }

    /// Everything there is to read. rust-analyzer passes the compiler's own
    /// rendering along — the snippet, the carets, the suggested rewrite —
    /// and nothing we could assemble says it better; elsewhere, the whole
    /// message and its notes.
    pub fn detail(&self) -> String {
        if let Some(rendered) = self.raw["data"]["rendered"].as_str() {
            return rendered.trim_end().to_string();
        }
        let mut out = self.raw["message"]
            .as_str()
            .unwrap_or(&self.message)
            .trim_end()
            .to_string();
        for note in self.notes() {
            out.push_str("\n➜ ");
            out.push_str(note);
        }
        out
    }
}

/// A place in a file: path, line, UTF-16 column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub path: PathBuf,
    pub line: usize,
    pub col: usize,
}

/// One entry of a document or workspace symbol list.
#[derive(Debug, Clone)]
pub struct Symbol {
    pub name: String,
    pub kind: &'static str,
    /// Nesting depth in a document outline, 0 for top level.
    pub depth: usize,
    /// The enclosing symbol's name, where the server said.
    pub container: String,
    pub location: Location,
}

pub enum Event {
    /// A definition to jump to: path, line, UTF-16 column.
    /// Places to go: what was asked for ("definition", "references", …) and
    /// where the server says it is.
    Locations(&'static str, Vec<Location>),
    Hover(String),
    /// A WorkspaceEdit to apply — from a rename, a code action, or the
    /// server's own `workspace/applyEdit` request.
    ApplyEdit(Value),
    /// Code actions (or bare Commands) available at the requested range.
    CodeActions(Vec<Value>),
    /// A resolved code action, ready to apply and run.
    CodeActionResolved(Value),
    /// The signature being typed, with the active parameter's char range in
    /// it; `None` when the server has nothing to say.
    Signature(Option<(String, Option<(usize, usize)>)>),
    /// A symbol list; true for workspace-wide results.
    Symbols(Vec<Symbol>, bool),
    /// TextEdits formatting the document the request was made for.
    Formatting(Vec<Value>),
    Diagnostics(PathBuf, Vec<Diagnostic>),
    /// A completion response, and whether it answers the ambient request made
    /// while an identifier was being typed rather than one the user asked for.
    Completions(Value, bool),
    /// `completionItem/resolve` came back, for an item still in the menu.
    CompletionResolved(Value),
    /// The same for one that has been accepted: its other edits (an import).
    CompletionAccepted(Value),
    /// Inlay hints for the requested document, as (line, UTF-16 column,
    /// label), parameter-name hints left out.
    InlayHints(Vec<(usize, usize, String)>),
    /// Semantic tokens for the requested document, as (line, UTF-16 start,
    /// UTF-16 length, highlight group); tokens with no group are left out.
    SemanticTokens(Vec<(usize, usize, usize, u8)>),
    /// The server's hints or tokens are out of date: ask again.
    RefreshDecorations,
    Status(String),
}

pub struct Client {
    /// The command line this server was spawned from — its identity, so
    /// documents are routed only to their own language's server.
    command: String,
    child: Child,
    /// Outgoing messages, handed to a writer thread. A pipe holds ~64 KB, and
    /// `didChange` sends the whole buffer — writing from the main loop meant a
    /// server that stopped reading for a moment froze the editor with it.
    tx_out: Sender<String>,
    rx: Receiver<Value>,
    next_id: i64,
    pending: HashMap<i64, &'static str>,
    ready: bool,
    /// Messages waiting for the initialize handshake to finish.
    queued: Vec<Value>,
    /// Per file: the LSP document version and the editor revision last synced.
    pub synced: HashMap<PathBuf, (i64, u64)>,
    /// The server answers `completionItem/resolve`.
    resolves: bool,
    /// Characters the server said should pop the completion menu, from its
    /// initialize result: `.` almost everywhere, `<` for Oxigen's `x <int>`.
    triggers: Vec<char>,
    /// Characters that should ask for signature help: `(` and `,` usually.
    signature_triggers: Vec<char>,
    /// `textDocumentSync.change`: 1 full text, 2 incremental.
    sync_kind: u64,
    /// The server can format documents itself.
    formatting: bool,
    /// The server answers `textDocument/inlayHint`.
    inlay_hints: bool,
    /// The highlight group of each semantic token type the server named in
    /// its legend; empty when it has no full-document semantic tokens.
    token_groups: Vec<u8>,
    /// Asking for diagnostics, for a server that won't send them by itself.
    pull: Option<Pull>,
    dead: bool,
}

/// `textDocument/diagnostic`, from a server that offers it.
///
/// Most that offer it publish diagnostics as well, and those are left to:
/// the first time one publishes for an open file, this is dropped along with
/// whatever it fetched. Only a server that never does (TypeScript 7) goes on
/// being asked. Crow doesn't declare pull support in `initialize`, because
/// that is what tells the others to stop publishing.
#[derive(Default)]
struct Pull {
    /// The server's name for this set of diagnostics, sent back if given.
    identifier: Option<String>,
    /// An edit to one file can change another's diagnostics.
    inter_file: bool,
    /// Open files whose diagnostics are out of date.
    due: HashSet<PathBuf>,
    /// Not before this, after the server asked to be tried again.
    retry_at: Option<Instant>,
    files: HashMap<PathBuf, Pulled>,
}

#[derive(Default)]
struct Pulled {
    /// The request in flight, and the editor revision it is about.
    asked: Option<(i64, u64)>,
    /// The last answer's id: the server can say "unchanged" instead of
    /// sending the same list again.
    result_id: Option<String>,
}

/// How long to leave a server that cancelled a pull before asking again.
const PULL_RETRY: Duration = Duration::from_millis(250);

impl Client {
    /// Spawn a server from a command line like `"pyright-langserver --stdio"`.
    pub fn spawn(root: &Path, command: &str) -> Option<Client> {
        let mut parts = command.split_whitespace();
        let mut child = Command::new(parts.next()?)
            .args(parts)
            .current_dir(root) // so `npx …` finds the project's own tools
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;

        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Some(msg) = read_message(&mut reader) {
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });

        let (tx_out, rx_out) = channel::<String>();
        std::thread::spawn(move || {
            while let Ok(body) = rx_out.recv() {
                if write!(stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).is_err()
                    || stdin.flush().is_err()
                {
                    break; // server gone; `poll` notices via the reader thread
                }
            }
        });

        let mut client = Client {
            command: command.to_string(),
            child,
            tx_out,
            rx,
            next_id: 0,
            pending: HashMap::new(),
            ready: false,
            queued: Vec::new(),
            synced: HashMap::new(),
            resolves: false,
            triggers: Vec::new(),
            signature_triggers: Vec::new(),
            sync_kind: 1,
            formatting: false,
            inlay_hints: false,
            token_groups: Vec::new(),
            pull: None,
            dead: false,
        };
        client.send_request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": uri_from_path(root),
                "capabilities": {
                    "workspace": {
                        "applyEdit": true,
                        "workspaceEdit": { "documentChanges": true },
                        "symbol": {},
                        "executeCommand": {}
                    },
                    "textDocument": {
                        "synchronization": { "didSave": true },
                        "publishDiagnostics": {},
                        "hover": { "contentFormat": ["markdown", "plaintext"] },
                        "completion": { "completionItem": {
                            "snippetSupport": true,
                            "documentationFormat": ["markdown", "plaintext"],
                            "resolveSupport": { "properties": [
                                "documentation", "detail", "additionalTextEdits"
                            ]}
                        }},
                        "references": {},
                        "inlayHint": {},
                        "semanticTokens": {
                            "requests": { "full": true },
                            "tokenTypes": SEMANTIC_TYPES,
                            "tokenModifiers": [],
                            "formats": ["relative"]
                        },
                        "rename": {},
                        "formatting": {},
                        "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                        "signatureHelp": { "signatureInformation": {
                            "parameterInformation": { "labelOffsetSupport": true }
                        }},
                        "codeAction": {
                            "codeActionLiteralSupport": { "codeActionKind": { "valueSet": [
                                "", "quickfix", "refactor", "refactor.extract",
                                "refactor.inline", "refactor.rewrite", "source",
                                "source.organizeImports"
                            ]}},
                            "resolveSupport": { "properties": ["edit"] }
                        }
                    }
                }
            }),
            "initialize",
        );
        Some(client)
    }

    // ---- outgoing ----------------------------------------------------------

    fn write(&mut self, msg: &Value) {
        let _ = self.tx_out.send(msg.to_string());
    }

    /// Send now if the handshake is done, otherwise queue.
    fn send(&mut self, msg: Value) {
        if self.ready {
            self.write(&msg);
        } else {
            self.queued.push(msg);
        }
    }

    fn send_request(&mut self, method: &str, params: Value, tag: &'static str) {
        self.next_id += 1;
        self.pending.insert(self.next_id, tag);
        let msg = json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params});
        if tag == "initialize" {
            self.write(&msg);
        } else {
            self.send(msg);
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    pub fn did_open(&mut self, path: &Path, text: String, revision: u64) {
        self.synced.insert(path.to_path_buf(), (1, revision));
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {
                "uri": uri_from_path(path),
                "languageId": language_id(path),
                "version": 1,
                "text": text
            }}),
        );
        self.diagnostics_due(path);
    }

    pub fn did_change(&mut self, path: &Path, text: String, revision: u64) {
        let version = {
            let entry = self.synced.entry(path.to_path_buf()).or_insert((0, 0));
            entry.0 += 1;
            entry.1 = revision;
            entry.0
        };
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": uri_from_path(path), "version": version},
                "contentChanges": [{"text": text}]
            }),
        );
        self.diagnostics_due(path);
    }

    /// Only the changed ranges, when the server takes incremental sync.
    pub fn did_change_incremental(
        &mut self,
        path: &Path,
        changes: Vec<crate::document::LspChange>,
        revision: u64,
    ) {
        let version = {
            let entry = self.synced.entry(path.to_path_buf()).or_insert((0, 0));
            entry.0 += 1;
            entry.1 = revision;
            entry.0
        };
        let events: Vec<Value> = changes
            .into_iter()
            .map(|c| {
                json!({
                    "range": {
                        "start": {"line": c.start.0, "character": c.start.1},
                        "end": {"line": c.end.0, "character": c.end.1}
                    },
                    "text": c.text
                })
            })
            .collect();
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": uri_from_path(path), "version": version},
                "contentChanges": events
            }),
        );
        self.diagnostics_due(path);
    }

    /// Whether `did_change_incremental` is understood here.
    pub fn incremental(&self) -> bool {
        self.sync_kind == 2
    }

    pub fn did_save(&mut self, path: &Path) {
        if self.synced.contains_key(path) {
            self.notify(
                "textDocument/didSave",
                json!({"textDocument": {"uri": uri_from_path(path)}}),
            );
            self.diagnostics_due(path);
        }
    }

    pub fn did_close(&mut self, path: &Path) {
        if self.synced.remove(path).is_some() {
            self.notify(
                "textDocument/didClose",
                json!({"textDocument": {"uri": uri_from_path(path)}}),
            );
        }
    }

    /// Any request; the answer comes back as an `Event` chosen by `tag`.
    pub fn request(&mut self, method: &str, params: Value, tag: &'static str) {
        self.send_request(method, params, tag);
    }

    /// Whether typing `c` should ask for signature help.
    pub fn triggers_signature(&self, c: char) -> bool {
        self.signature_triggers.contains(&c)
    }

    pub fn can_format(&self) -> bool {
        self.formatting
    }

    /// The server can send inlay hints, or semantic tokens. Only known once
    /// the handshake is done.
    pub fn can_decorate(&self) -> bool {
        self.ready && (self.inlay_hints || !self.token_groups.is_empty())
    }

    /// Ask for the inlay hints and semantic tokens of a whole document, as
    /// far as the server offers each; they arrive as events.
    pub fn request_decorations(&mut self, path: &Path, lines: usize) {
        let doc = json!({"uri": uri_from_path(path)});
        if self.inlay_hints {
            let range = json!({"start": {"line": 0, "character": 0},
                               "end": {"line": lines, "character": 0}});
            self.send_request(
                "textDocument/inlayHint",
                json!({"textDocument": doc, "range": range}),
                "inlay_hints",
            );
        }
        if !self.token_groups.is_empty() {
            self.send_request(
                "textDocument/semanticTokens/full",
                json!({"textDocument": doc}),
                "semantic_tokens",
            );
        }
    }

    /// `path` was opened, changed or saved: what was pulled for it, and for
    /// any file that may depend on it, is out of date.
    fn diagnostics_due(&mut self, path: &Path) {
        let Some(pull) = self.pull.as_mut() else {
            return;
        };
        if pull.inter_file {
            pull.due.extend(self.synced.keys().cloned());
        } else {
            pull.due.insert(path.to_path_buf());
        }
    }

    /// Ask for the diagnostics that are out of date, if this server has to
    /// be asked. They arrive as `Event::Diagnostics`, like published ones.
    pub fn pull_diagnostics(&mut self) {
        let Some(pull) = self.pull.as_mut() else {
            return;
        };
        if pull.due.is_empty() || pull.retry_at.is_some_and(|t| Instant::now() < t) {
            return;
        }
        pull.retry_at = None;
        let identifier = pull.identifier.clone();
        for path in std::mem::take(&mut pull.due) {
            let Some(&(_, revision)) = self.synced.get(&path) else {
                continue;
            };
            let mut params = json!({"textDocument": {"uri": uri_from_path(&path)}});
            if let Some(id) = &identifier {
                params["identifier"] = json!(id);
            }
            let last = self.pull.as_mut().and_then(|p| p.files.remove(&path));
            let Pulled { asked, result_id } = last.unwrap_or_default();
            if let Some(id) = &result_id {
                params["previousResultId"] = json!(id);
            }
            // Still working on the text before this edit: never mind it.
            if let Some((id, _)) = asked {
                self.cancel(id);
            }
            self.send_request("textDocument/diagnostic", params, "diagnostics");
            let asked = Some((self.next_id, revision));
            if let Some(pull) = self.pull.as_mut() {
                pull.files.insert(path, Pulled { asked, result_id });
            }
        }
    }

    /// Give up on a request; its answer, if one still comes, is ignored.
    fn cancel(&mut self, id: i64) {
        self.pending.remove(&id);
        self.notify("$/cancelRequest", json!({"id": id}));
    }

    /// The answer to a pull: the file's whole list, "unchanged", or an error.
    fn finish_pull(&mut self, id: i64, msg: &Value, events: &mut Vec<Event>) {
        let Some(pull) = self.pull.as_mut() else {
            return;
        };
        let Some((path, file)) = pull
            .files
            .iter_mut()
            .find(|(_, f)| f.asked.is_some_and(|(asked, _)| asked == id))
        else {
            return;
        };
        let revision = file.asked.take().map(|(_, revision)| revision);
        if let Some(err) = msg.get("error") {
            // The server dropped it for being busy or overtaken, which is
            // worth another try. Any other failure waits for the next edit.
            let again = match err["code"].as_i64() {
                Some(-32800 | -32801) => true,
                Some(-32802) => err["data"]["retriggerRequest"].as_bool().unwrap_or(true),
                _ => false,
            };
            if again {
                pull.due.insert(path.clone());
                pull.retry_at = Some(Instant::now() + PULL_RETRY);
            }
            return;
        }
        // About text since edited, which made the file due again.
        if self.synced.get(path).map(|&(_, synced)| synced) != revision {
            return;
        }
        let result = &msg["result"];
        // "unchanged" has no items: what is on screen stands.
        let Some(items) = result["items"].as_array() else {
            return;
        };
        file.result_id = result["resultId"].as_str().map(str::to_string);
        events.push(Event::Diagnostics(
            published_path(path),
            items.iter().filter_map(parse_diagnostic).collect(),
        ));
    }

    /// The server published diagnostics for `path`. If that is an open file,
    /// it needs no asking: stop, and take back what asking had turned up, so
    /// nothing is left that its own updates won't clear.
    fn stop_pulling_if_open(&mut self, path: &Path, events: &mut Vec<Event>) {
        if self.pull.is_none() || !self.synced.keys().any(|p| published_path(p) == path) {
            return;
        }
        let files = self.pull.take().map(|p| p.files).unwrap_or_default();
        for (path, file) in files {
            if let Some((id, _)) = file.asked {
                self.cancel(id);
            }
            events.push(Event::Diagnostics(published_path(&path), Vec::new()));
        }
    }

    /// A request at a cursor position; `tag` is "definition" or "hover".
    pub fn request_position(
        &mut self,
        tag: &'static str,
        method: &str,
        path: &Path,
        line: usize,
        utf16_col: usize,
    ) {
        self.send_request(
            method,
            json!({
                "textDocument": {"uri": uri_from_path(path)},
                "position": {"line": line, "character": utf16_col}
            }),
            tag,
        );
    }

    /// Ask the server to fill in what it left out of a completion item: the
    /// docs of one in the menu, or the other edits of one just accepted.
    pub fn resolve_completion(&mut self, item: Value, accepted: bool) {
        if self.resolves {
            let tag = if accepted {
                "resolve_accepted"
            } else {
                "resolve"
            };
            self.send_request("completionItem/resolve", item, tag);
        }
    }

    pub fn shutdown(mut self) {
        // Close what we opened and say goodbye properly; servers that keep
        // caches (rust-analyzer's, say) flush them on `shutdown`.
        for path in self.synced.keys().cloned().collect::<Vec<_>>() {
            self.did_close(&path);
        }
        if self.ready {
            self.send_request("shutdown", Value::Null, "shutdown");
        }
        let body = json!({"jsonrpc": "2.0", "method": "exit"});
        self.write(&body);
        // A moment for the writer thread to deliver the goodbyes before the
        // kill below makes them moot.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    // ---- incoming ----------------------------------------------------------

    pub fn is_dead(&self) -> bool {
        self.dead
    }

    pub fn command(&self) -> &str {
        &self.command
    }

    /// Whether typing `c` should ask this server for completions, per the
    /// trigger characters it advertised.
    pub fn triggers_completion(&self, c: char) -> bool {
        self.triggers.contains(&c)
    }

    pub fn poll(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        loop {
            match self.rx.try_recv() {
                Ok(msg) => self.handle(msg, &mut events),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if !self.dead {
                        self.dead = true;
                        let name = self.program();
                        events.push(Event::Status(format!("{name} exited — :lsp-restart")));
                    }
                    break;
                }
            }
        }
        events
    }

    /// A message meant for the user. Errors and warnings reach the status
    /// line — a project that failed to load explains every feature that then
    /// doesn't work; chattier ones don't.
    fn server_says(&self, params: &Value, events: &mut Vec<Event>) {
        let first = params["message"].as_str().and_then(|m| m.lines().next());
        if let (Some(1 | 2), Some(text)) = (params["type"].as_u64(), first) {
            events.push(Event::Status(format!("{}: {text}", self.program())));
        }
    }

    /// The server's program name, without its arguments.
    fn program(&self) -> &str {
        self.command.split_whitespace().next().unwrap_or("server")
    }

    /// What to do about typescript-language-server not finding a TypeScript
    /// it can drive. Its own message says to install `typescript`, which is
    /// no help when that is there: TypeScript 7 has no tsserver.js, but is a
    /// language server itself. Kept to one 80-column status line.
    fn missing_tsserver_help(&self, error: &str) -> Option<String> {
        if !error.contains("valid TypeScript installation") && !error.contains("no tsserver.js") {
            return None;
        }
        let ext = self
            .synced
            .keys()
            .find_map(|p| p.extension()?.to_str())
            .unwrap_or("ts");
        Some(format!(
            "no tsserver.js: needs typescript@6, or for 7, [lsp] {ext} = \"tsc --lsp --stdio\""
        ))
    }

    fn handle(&mut self, mut msg: Value, events: &mut Vec<Event>) {
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").cloned();

        match (method, id) {
            // A request from the server: answer with an empty default so the
            // server never stalls waiting on us.
            (Some(m), Some(id)) => {
                if matches!(
                    m,
                    "workspace/inlayHint/refresh" | "workspace/semanticTokens/refresh"
                ) {
                    events.push(Event::RefreshDecorations);
                }
                // Its buttons aren't offered, which null says; its text is.
                if m == "window/showMessageRequest" {
                    self.server_says(&msg["params"], events);
                }
                if m == "workspace/applyEdit" {
                    events.push(Event::ApplyEdit(msg["params"]["edit"].clone()));
                    self.write(&json!({"jsonrpc": "2.0", "id": id, "result": {"applied": true}}));
                    return;
                }
                let result = if m == "workspace/configuration" {
                    // An empty object per item, not null: "no settings, use
                    // your defaults". Taplo treats a null here as a failed
                    // config fetch and excludes every document.
                    let n = msg["params"]["items"].as_array().map_or(0, Vec::len);
                    Value::Array(vec![json!({}); n])
                } else {
                    Value::Null
                };
                self.write(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
            }
            // A notification from the server.
            (Some("textDocument/publishDiagnostics"), None) => {
                let params = &msg["params"];
                if let Some(path) = params["uri"].as_str().and_then(path_from_uri) {
                    let diags = params["diagnostics"]
                        .as_array()
                        .map(|a| a.iter().filter_map(parse_diagnostic).collect())
                        .unwrap_or_default();
                    self.stop_pulling_if_open(&path, events);
                    events.push(Event::Diagnostics(path, diags));
                }
            }
            (Some("window/showMessage"), None) => self.server_says(&msg["params"], events),
            (Some(_), None) => {} // progress, logs — ignore
            // A response to one of our requests.
            (None, Some(id)) => {
                let Some(id) = id.as_i64() else {
                    return;
                };
                let Some(tag) = self.pending.remove(&id) else {
                    return;
                };
                if tag == "diagnostics" {
                    self.finish_pull(id, &msg, events);
                    return;
                }
                if let Some(err) = msg.get("error") {
                    // Ambient requests fail quietly; ones the user asked for say why.
                    if !matches!(
                        tag,
                        "completion_typed"
                            | "resolve"
                            | "resolve_accepted"
                            | "signature"
                            | "shutdown"
                            | "inlay_hints"
                            | "semantic_tokens"
                    ) {
                        let text = err["message"].as_str().unwrap_or("request failed");
                        let help = (tag == "initialize")
                            .then(|| self.missing_tsserver_help(text))
                            .flatten();
                        events.push(Event::Status(
                            help.unwrap_or_else(|| format!("{tag}: {text}")),
                        ));
                    }
                    // A server that won't initialize never gets ready: drop
                    // it, or every later request queues forever in silence.
                    if tag == "initialize" {
                        self.dead = true;
                    }
                    return;
                }
                let result = &msg["result"];
                match tag {
                    "initialize" => {
                        self.ready = true;
                        let caps = &result["capabilities"];
                        let chars = |v: &Value| -> Vec<char> {
                            v.as_array()
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|c| c.as_str()?.chars().next())
                                        .collect()
                                })
                                .unwrap_or_default()
                        };
                        self.triggers = chars(&caps["completionProvider"]["triggerCharacters"]);
                        self.signature_triggers =
                            chars(&caps["signatureHelpProvider"]["triggerCharacters"]);
                        self.signature_triggers
                            .extend(chars(&caps["signatureHelpProvider"]["retriggerCharacters"]));
                        self.resolves = caps["completionProvider"]["resolveProvider"] == true;
                        self.sync_kind = match &caps["textDocumentSync"] {
                            Value::Number(n) => n.as_u64().unwrap_or(1),
                            v => v["change"].as_u64().unwrap_or(1),
                        };
                        let offered = |v: &Value| match v {
                            Value::Bool(b) => *b,
                            Value::Object(_) => true,
                            _ => false,
                        };
                        self.formatting = offered(&caps["documentFormattingProvider"]);
                        self.inlay_hints = offered(&caps["inlayHintProvider"]);
                        let diagnostics = &caps["diagnosticProvider"];
                        self.pull = offered(diagnostics).then(|| Pull {
                            identifier: diagnostics["identifier"].as_str().map(str::to_string),
                            inter_file: diagnostics["interFileDependencies"] == true,
                            // Files opened while the server was starting.
                            due: self.synced.keys().cloned().collect(),
                            ..Pull::default()
                        });
                        let tokens = &caps["semanticTokensProvider"];
                        if offered(&tokens["full"]) {
                            self.token_groups = tokens["legend"]["tokenTypes"]
                                .as_array()
                                .map(|types| {
                                    types
                                        .iter()
                                        .map(|t| semantic_group(t.as_str().unwrap_or("")))
                                        .collect()
                                })
                                .unwrap_or_default();
                        }
                        self.write(
                            &json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
                        );
                        for queued in std::mem::take(&mut self.queued) {
                            self.write(&queued);
                        }
                    }
                    "definition" | "type definition" | "implementation" | "references" => {
                        events.push(Event::Locations(tag, parse_locations(result)))
                    }
                    "hover" => match hover_text(result) {
                        Some(text) => events.push(Event::Hover(text)),
                        None => events.push(Event::Status("no hover info".into())),
                    },
                    "completion" | "completion_typed" => {
                        // Taken, not copied: it can run to megabytes.
                        events.push(Event::Completions(
                            msg["result"].take(),
                            tag == "completion_typed",
                        ))
                    }
                    "resolve" => events.push(Event::CompletionResolved(msg["result"].take())),
                    "resolve_accepted" => {
                        events.push(Event::CompletionAccepted(msg["result"].take()))
                    }
                    "rename" => {
                        if result.is_null() {
                            events.push(Event::Status("nothing to rename here".into()));
                        } else {
                            events.push(Event::ApplyEdit(result.clone()));
                        }
                    }
                    "code_action" => events.push(Event::CodeActions(
                        result.as_array().cloned().unwrap_or_default(),
                    )),
                    "code_action_resolve" => events.push(Event::CodeActionResolved(result.clone())),
                    "signature" => events.push(Event::Signature(parse_signature(result))),
                    "symbols" => events.push(Event::Symbols(parse_symbols(result), false)),
                    "workspace_symbols" => events.push(Event::Symbols(parse_symbols(result), true)),
                    "formatting" => events.push(Event::Formatting(
                        result.as_array().cloned().unwrap_or_default(),
                    )),
                    "inlay_hints" => events.push(Event::InlayHints(parse_inlay_hints(result))),
                    "semantic_tokens" => events.push(Event::SemanticTokens(decode_tokens(
                        result["data"]
                            .as_array()
                            .map(Vec::as_slice)
                            .unwrap_or_default(),
                        &self.token_groups,
                    ))),
                    _ => {}
                }
            }
            (None, None) => {}
        }
    }
}

/// The semantic token types crow asks for: the standard set.
const SEMANTIC_TYPES: &[&str] = &[
    "namespace",
    "type",
    "class",
    "enum",
    "interface",
    "struct",
    "typeParameter",
    "parameter",
    "variable",
    "property",
    "enumMember",
    "event",
    "function",
    "method",
    "macro",
    "keyword",
    "modifier",
    "comment",
    "string",
    "number",
    "regexp",
    "operator",
    "decorator",
];

/// The highlight group (see `syntax::group_of`) a semantic token type
/// paints, or 0 to leave tree-sitter's color alone. Only names that tell
/// more than the grammar can are mapped — what a capitalised word is, that
/// an identifier is a macro or a constant; keywords, strings, comments and
/// plain variables stay tree-sitter's.
fn semantic_group(token_type: &str) -> u8 {
    match token_type {
        "type" | "class" | "enum" | "interface" | "struct" | "typeParameter" | "typeAlias"
        | "builtinType" | "property" => 5,
        "function" | "method" => 4,
        "macro" | "decorator" | "attribute" | "derive" => 7,
        "enumMember" | "constant" => 6,
        _ => 0,
    }
}

/// `semanticTokens/full`'s data — five numbers per token, its line and start
/// relative to the token before — as absolute (line, start, length, group).
fn decode_tokens(data: &[Value], groups: &[u8]) -> Vec<(usize, usize, usize, u8)> {
    let nums: Vec<usize> = data
        .iter()
        .map(|v| v.as_u64().unwrap_or(0) as usize)
        .collect();
    let (mut line, mut start) = (0, 0);
    let mut out = Vec::new();
    for t in nums.as_chunks::<5>().0 {
        if t[0] > 0 {
            line += t[0];
            start = t[1];
        } else {
            start += t[1];
        }
        let group = groups.get(t[3]).copied().unwrap_or(0);
        if group != 0 {
            out.push((line, start, t[2], group));
        }
    }
    out
}

/// InlayHint[] as (line, UTF-16 column, label). Parameter-name hints (kind
/// 2) are dropped: shown at the end of the line they would only list names.
fn parse_inlay_hints(result: &Value) -> Vec<(usize, usize, String)> {
    result
        .as_array()
        .into_iter()
        .flatten()
        .filter(|h| h["kind"].as_u64() != Some(2))
        .filter_map(|h| {
            let label = match &h["label"] {
                Value::String(s) => s.clone(),
                Value::Array(parts) => parts.iter().filter_map(|p| p["value"].as_str()).collect(),
                _ => return None,
            };
            Some((
                h["position"]["line"].as_u64()? as usize,
                h["position"]["character"].as_u64()? as usize,
                label.trim().to_string(),
            ))
        })
        .collect()
}

fn parse_diagnostic(v: &Value) -> Option<Diagnostic> {
    Some(Diagnostic {
        line: v["range"]["start"]["line"].as_u64()? as usize,
        col: v["range"]["start"]["character"].as_u64().unwrap_or(0) as usize,
        severity: v["severity"].as_u64().unwrap_or(2) as u8,
        message: v["message"].as_str()?.lines().next()?.to_string(),
        raw: v.clone(),
    })
}

/// Every location in a Location / Location[] / LocationLink[] result.
fn parse_locations(result: &Value) -> Vec<Location> {
    let one = |loc: &Value| -> Option<Location> {
        let (uri, range) = match loc.get("uri") {
            Some(u) => (u, loc.get("range")?),
            None => (
                loc.get("targetUri")?,
                loc.get("targetSelectionRange")
                    .or_else(|| loc.get("targetRange"))?,
            ),
        };
        Some(Location {
            path: path_from_uri(uri.as_str()?)?,
            line: range["start"]["line"].as_u64()? as usize,
            col: range["start"]["character"].as_u64()? as usize,
        })
    };
    match result {
        Value::Array(items) => items.iter().filter_map(one).collect(),
        Value::Null => Vec::new(),
        single => one(single).into_iter().collect(),
    }
}

/// The active signature's label and the char range of its active parameter.
fn parse_signature(result: &Value) -> Option<(String, Option<(usize, usize)>)> {
    let sigs = result["signatures"].as_array()?;
    let active = result["activeSignature"].as_u64().unwrap_or(0) as usize;
    let sig = sigs.get(active).or_else(|| sigs.first())?;
    let label = sig["label"].as_str()?.to_string();
    let param_idx = sig["activeParameter"]
        .as_u64()
        .or_else(|| result["activeParameter"].as_u64());
    let range = param_idx
        .and_then(|i| sig["parameters"].as_array()?.get(i as usize).cloned())
        .and_then(|p| match &p["label"] {
            // A substring of the label: find it.
            Value::String(s) => {
                let byte = label.find(s.as_str())?;
                let start = label[..byte].chars().count();
                Some((start, start + s.chars().count()))
            }
            // [start, end) in UTF-16 units of the label.
            Value::Array(pair) => {
                let (a, b) = (
                    pair.first()?.as_u64()? as usize,
                    pair.get(1)?.as_u64()? as usize,
                );
                let to_char = |units: usize| {
                    let mut seen = 0;
                    label
                        .chars()
                        .take_while(|c| {
                            let keep = seen < units;
                            seen += c.len_utf16();
                            keep
                        })
                        .count()
                };
                Some((to_char(a), to_char(b)))
            }
            _ => None,
        });
    Some((label, range))
}

/// DocumentSymbol[] (a tree, flattened with depths) or SymbolInformation[].
fn parse_symbols(result: &Value) -> Vec<Symbol> {
    fn walk(
        items: &[Value],
        depth: usize,
        container: &str,
        path: Option<&Path>,
        out: &mut Vec<Symbol>,
    ) {
        for item in items {
            let Some(name) = item["name"].as_str() else {
                continue;
            };
            let kind = symbol_kind(item["kind"].as_u64().unwrap_or(0));
            // DocumentSymbol: a range in the requested file. SymbolInformation:
            // a full location with its own uri.
            let location =
                if let Some(range) = item.get("selectionRange").or_else(|| item.get("range")) {
                    path.map(|p| Location {
                        path: p.to_path_buf(),
                        line: range["start"]["line"].as_u64().unwrap_or(0) as usize,
                        col: range["start"]["character"].as_u64().unwrap_or(0) as usize,
                    })
                } else {
                    parse_locations(&item["location"]).into_iter().next()
                };
            let Some(location) = location else {
                continue;
            };
            let own_container = item["containerName"].as_str().unwrap_or(container);
            out.push(Symbol {
                name: name.to_string(),
                kind,
                depth,
                container: own_container.to_string(),
                location,
            });
            if let Some(children) = item["children"].as_array() {
                walk(children, depth + 1, name, path, out);
            }
        }
    }
    let mut out = Vec::new();
    if let Some(items) = result.as_array() {
        // DocumentSymbols carry no uri; the editor fills the path in.
        walk(items, 0, "", Some(Path::new("")), &mut out);
    }
    out
}

fn symbol_kind(n: u64) -> &'static str {
    match n {
        1 => "file",
        2 => "module",
        3 => "namespace",
        4 => "package",
        5 => "class",
        6 => "method",
        7 => "property",
        8 => "field",
        9 => "constructor",
        10 => "enum",
        11 => "interface",
        12 => "function",
        13 => "variable",
        14 => "constant",
        15 => "string",
        16 => "number",
        17 => "boolean",
        18 => "array",
        19 => "object",
        20 => "key",
        21 => "null",
        22 => "enum member",
        23 => "struct",
        24 => "event",
        25 => "operator",
        26 => "type parameter",
        _ => "symbol",
    }
}

/// One entry of the completion menu.
#[derive(Debug, Clone, Default)]
pub struct Candidate {
    pub label: String,
    /// What accepting it puts in.
    pub text: String,
    /// `text` is snippet syntax.
    pub snippet: bool,
    /// How many chars before the cursor it replaces: what was typed of it.
    pub typed: usize,
    /// Signature and docs; `None` until the server has been asked for them.
    pub docs: Option<String>,
    /// What typing is matched against, in lowercase.
    filter: String,
    sort: Option<String>,
    /// The item as the server sent it, which resolving it wants back. Null
    /// for crow's own words and paths.
    pub raw: Value,
    /// `raw` has been through `completionItem/resolve`.
    pub resolved: bool,
}

impl Candidate {
    /// A word or path of crow's own.
    pub fn plain(text: String, typed: usize) -> Candidate {
        Candidate {
            label: text.clone(),
            filter: text.to_lowercase(),
            text,
            typed,
            ..Candidate::default()
        }
    }

    /// A server's CompletionItem, if it goes with `typed`, the (lowercase)
    /// text it would replace. Text preference is textEdit.newText >
    /// insertText > label.
    pub fn offered(item: Value, typed: &str) -> Option<Candidate> {
        let label = item["label"].as_str()?.trim();
        // Lists run to thousands; most are turned away here.
        let filter = item["filterText"].as_str().unwrap_or(label).to_lowercase();
        if !filter.starts_with(typed) {
            return None;
        }
        let text = item["textEdit"]["newText"]
            .as_str()
            .or_else(|| item["insertText"].as_str());
        Some(Candidate {
            label: label.to_string(),
            snippet: text.is_some() && item["insertTextFormat"].as_u64() == Some(2),
            text: text.unwrap_or(label).to_string(),
            typed: typed.chars().count(),
            docs: Some(item_info(&item)).filter(|d| !d.is_empty()),
            filter,
            sort: item["sortText"].as_str().map(str::to_string),
            raw: item,
            resolved: false,
        })
    }

    pub fn matches(&self, typed: &str) -> bool {
        self.filter.starts_with(typed)
    }
}

/// The items of a CompletionItem[] or CompletionList, and whether the server
/// left some out for want of more typing.
pub fn completion_items(mut result: Value) -> (Vec<Value>, bool) {
    let incomplete = result.get("isIncomplete") == Some(&Value::Bool(true));
    let items = match result.get_mut("items") {
        Some(items) => items.take(),
        None => result,
    };
    match items {
        Value::Array(items) => (items, incomplete),
        _ => (Vec::new(), incomplete),
    }
}

/// Put candidates in the server's order: by `sortText`, which stands in for
/// the label of any without one. A list with none at all is in order already.
pub fn sort_candidates(items: &mut [Candidate]) {
    if items.iter().any(|c| c.sort.is_some()) {
        items.sort_by(|a, b| {
            let key = |c: &Candidate| c.sort.clone().unwrap_or_else(|| c.label.clone());
            key(a).cmp(&key(b))
        });
    }
}

/// Where the text a completion item replaces begins, as (line, UTF-16 column).
pub fn completion_start(item: &Value) -> Option<(usize, usize)> {
    let start = &item["textEdit"]["range"]["start"];
    Some((
        start["line"].as_u64()? as usize,
        start["character"].as_u64()? as usize,
    ))
}

/// Signature (`detail`) and documentation of a completion item, for the
/// docs side panel. Empty when the server sent neither.
fn item_info(item: &Value) -> String {
    let detail = item["detail"].as_str().unwrap_or("").trim();
    let doc = item["documentation"]
        .as_str()
        .or_else(|| item["documentation"]["value"].as_str())
        .unwrap_or("");
    let doc = strip_fences(doc);
    match (detail.is_empty(), doc.is_empty()) {
        (false, false) => format!("{detail}\n\n{doc}"),
        (false, true) => detail.to_string(),
        (true, _) => doc,
    }
}

/// An LSP snippet's text with the syntax gone, and its tab stops as
/// (number, start, end) char ranges of that text. `${1:x}` leaves `x` and a
/// stop over it, `${1|a,b|}` its first choice, `$1` an empty stop; variables
/// (`$TM_FILENAME`, `${NAME:default}`) resolve to their default or nothing.
pub fn parse_snippet(text: &str) -> (String, Vec<(u32, usize, usize)>) {
    let chars: Vec<char> = text.chars().collect();
    let (mut out, mut stops, mut i) = (Vec::new(), Vec::new(), 0);
    snippet_body(&chars, &mut i, false, &mut out, &mut stops);
    (out.into_iter().collect(), stops)
}

/// Expand snippet text from `c[*i]` into `out`, up to the `}` closing it
/// when `nested`.
fn snippet_body(
    c: &[char],
    i: &mut usize,
    nested: bool,
    out: &mut Vec<char>,
    stops: &mut Vec<(u32, usize, usize)>,
) {
    let number = |i: &mut usize| {
        let from = *i;
        while c.get(*i).is_some_and(char::is_ascii_digit) {
            *i += 1;
        }
        c[from..*i].iter().collect::<String>().parse::<u32>().ok()
    };
    let name = |i: &mut usize| {
        let from = *i;
        while c
            .get(*i)
            .is_some_and(|ch| ch.is_alphanumeric() || *ch == '_')
        {
            *i += 1;
        }
        *i > from
    };
    while let Some(&ch) = c.get(*i) {
        *i += 1;
        match ch {
            '}' if nested => return,
            '\\' if matches!(c.get(*i), Some('$' | '}' | '\\')) => {
                out.push(c[*i]);
                *i += 1;
            }
            '$' if c.get(*i) == Some(&'{') => {
                *i += 1;
                let start = out.len();
                let n = number(i);
                if n.is_none() {
                    name(i);
                }
                match c.get(*i) {
                    Some(':') => {
                        *i += 1;
                        snippet_body(c, i, true, out, stops);
                    }
                    Some('|') => {
                        // A choice: the first option stands.
                        *i += 1;
                        let mut first = true;
                        while let Some(&ch) = c.get(*i) {
                            *i += 1;
                            match ch {
                                '|' => break,
                                ',' => first = false,
                                '\\' if first && *i < c.len() => {
                                    out.push(c[*i]);
                                    *i += 1;
                                }
                                _ if first => out.push(ch),
                                _ => {}
                            }
                        }
                        *i += 1; // the `}`
                    }
                    _ => {
                        while c.get(*i).is_some_and(|&ch| ch != '}') {
                            *i += 1;
                        }
                        *i += 1;
                    }
                }
                if let Some(n) = n {
                    stops.push((n, start, out.len()));
                }
            }
            '$' => {
                if let Some(n) = number(i) {
                    stops.push((n, out.len(), out.len()));
                } else if !name(i) {
                    out.push('$');
                }
            }
            _ => out.push(ch),
        }
    }
}

/// The full hover text out of the various shapes hover contents can take:
/// signature, description, and examples, with the markdown fences dropped.
fn hover_text(result: &Value) -> Option<String> {
    let contents = result.get("contents")?;
    let raw = if let Some(s) = contents.as_str() {
        s.to_string()
    } else if let Some(v) = contents.get("value").and_then(Value::as_str) {
        v.to_string()
    } else {
        // MarkedString[]: the signature is usually first and the prose after
        // it, so all of them together are the answer, not just the first.
        let parts: Vec<String> = contents
            .as_array()?
            .iter()
            .filter_map(|part| {
                part.as_str()
                    .map(str::to_string)
                    .or_else(|| Some(part.get("value")?.as_str()?.to_string()))
            })
            .collect();
        if parts.is_empty() {
            return None;
        }
        parts.join("\n\n")
    };
    let text = strip_fences(&raw);
    (!text.is_empty()).then_some(text)
}

/// Markdown without the ``` fence lines and horizontal rules; code inside
/// the fences — the examples — stays.
fn strip_fences(markdown: &str) -> String {
    let lines: Vec<&str> = markdown
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim_start().starts_with("```") && l.trim() != "---")
        .collect();
    lines.join("\n").trim().to_string()
}

// ---- wire format -----------------------------------------------------------

/// One `Content-Length`-framed JSON-RPC message, or `None` on EOF.
fn read_message(r: &mut impl BufRead) -> Option<Value> {
    let mut len: Option<usize> = None;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some(v) = line.strip_prefix("Content-Length:") {
            len = v.trim().parse().ok();
        }
    }
    let mut buf = vec![0u8; len?];
    r.read_exact(&mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}

/// LSP languageId from a file extension; the extension itself is a decent
/// fallback for anything not listed.
pub fn language_id(path: &Path) -> &str {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    match ext {
        "rs" => "rust",
        "py" => "python",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "typescriptreact",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" => "cpp",
        "rb" => "ruby",
        "kt" => "kotlin",
        "hs" => "haskell",
        "ex" | "exs" => "elixir",
        "md" => "markdown",
        "sh" | "bash" => "shellscript",
        "yml" => "yaml",
        "htm" => "html",
        "oxi" => "oxigen",
        other => other,
    }
}

pub fn uri_from_path(path: &Path) -> String {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut uri = String::from("file://");
    for b in path.to_string_lossy().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'.' | b'-' | b'_' | b'~' => {
                uri.push(b as char)
            }
            _ => uri.push_str(&format!("%{b:02X}")),
        }
    }
    uri
}

/// `path` as a server names it when publishing: what diagnostics are kept by.
fn published_path(path: &Path) -> PathBuf {
    path_from_uri(&uri_from_path(path)).unwrap_or_else(|| path.to_path_buf())
}

pub fn path_from_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let mut bytes = Vec::with_capacity(rest.len());
    let mut it = rest.bytes();
    while let Some(b) = it.next() {
        if b == b'%' {
            let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
            bytes.push(hex(it.next()?)? * 16 + hex(it.next()?)?);
        } else {
            bytes.push(b);
        }
    }
    Some(PathBuf::from(String::from_utf8(bytes).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_tokens_decode_relative_positions() {
        // Legend: 0 = variable (left alone), 1 = function, 2 = struct.
        let groups = [0, 4, 5];
        let data: Vec<Value> = [0, 3, 4, 1, 0, 0, 5, 1, 0, 0, 2, 4, 6, 2, 0]
            .iter()
            .map(|&n| json!(n))
            .collect();
        assert_eq!(
            decode_tokens(&data, &groups),
            vec![(0, 3, 4, 4), (2, 4, 6, 5)],
            "same-line starts add up, a new line resets; ungrouped tokens drop"
        );
    }

    #[test]
    fn inlay_hints_keep_types_and_drop_parameter_names() {
        let result = json!([
            {"position": {"line": 1, "character": 5}, "label": ": i32", "kind": 1},
            {"position": {"line": 2, "character": 9}, "label": "count:", "kind": 2},
            {"position": {"line": 3, "character": 0},
             "label": [{"value": ": Vec<"}, {"value": "u8"}, {"value": ">"}]}
        ]);
        assert_eq!(
            parse_inlay_hints(&result),
            vec![(1, 5, ": i32".into()), (3, 0, ": Vec<u8>".into())]
        );
    }

    #[test]
    fn snippets_expand_to_text_and_stops() {
        assert_eq!(parse_snippet("plain"), ("plain".into(), vec![]));
        assert_eq!(
            parse_snippet("f(${1:a}, $2)$0"),
            ("f(a, )".into(), vec![(1, 2, 3), (2, 5, 5), (0, 6, 6)])
        );
        assert_eq!(
            parse_snippet("${1:outer ${2:in}}"),
            ("outer in".into(), vec![(2, 6, 8), (1, 0, 8)])
        );
        assert_eq!(parse_snippet("${1|one,two|}").0, "one");
        assert_eq!(
            parse_snippet("\\$x $TM_FILENAME ${NAME:dflt} $ ").0,
            "$x  dflt $ "
        );
    }

    /// What rust-analyzer really sends for rustc's E0106: the suggestions
    /// ride in `relatedInformation`, the compiler's rendering in `data`.
    #[test]
    fn a_compiler_diagnostic_keeps_its_suggestions() {
        let d = parse_diagnostic(&json!({
            "range": {"start": {"line": 0, "character": 24}},
            "severity": 1,
            "message": "missing lifetime specifier\nexpected named lifetime parameter",
            "relatedInformation": [
                {"message": "consider using the `'static` lifetime: `'static `"},
                {"message": "instead, return an owned value: `String`"}
            ],
            "data": {"rendered": "error[E0106]: missing lifetime specifier\nhelp: consider\n\n"}
        }))
        .unwrap();
        assert_eq!(d.message, "missing lifetime specifier");
        assert_eq!(d.notes().count(), 2);
        assert!(d.detail().ends_with("help: consider"));
        assert!(!d.is_echo());

        // The help republished as a hint: no note of its own, and no
        // rendering, so the detail is assembled from the message.
        let echo = parse_diagnostic(&json!({
            "range": {"start": {"line": 0, "character": 25}},
            "severity": 4,
            "message": "consider using the `'static` lifetime",
            "relatedInformation": [{"message": "original diagnostic"}]
        }))
        .unwrap();
        assert!(echo.is_echo());
        assert_eq!(echo.notes().count(), 0);
        assert_eq!(echo.detail(), "consider using the `'static` lifetime");
        // The error with a suggestion outranks a bare one and any hint.
        assert!(d.rank() < echo.rank());
    }
    use std::io::Cursor;

    #[test]
    fn frames_parse() {
        let body = r#"{"jsonrpc":"2.0","method":"x"}"#;
        let framed = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
        let msg = read_message(&mut Cursor::new(framed)).unwrap();
        assert_eq!(msg["method"], "x");
        assert!(read_message(&mut Cursor::new("")).is_none());
    }

    #[test]
    fn uri_roundtrips_spaces() {
        let path = PathBuf::from("/tmp/a dir/file.rs");
        let uri = uri_from_path(&path);
        assert!(uri.contains("%20"));
        assert_eq!(path_from_uri(&uri).unwrap(), path);
    }

    #[test]
    fn locations_parse_in_all_shapes() {
        let first = |v: &Value| {
            let l = parse_locations(v).remove(0);
            (l.path, l.line, l.col)
        };
        let loc = json!({"uri": "file:///a.rs", "range": {"start": {"line": 3, "character": 7}}});
        assert_eq!(first(&loc), (PathBuf::from("/a.rs"), 3, 7));
        let link = json!([{"targetUri": "file:///b.rs",
            "targetSelectionRange": {"start": {"line": 1, "character": 2}}}]);
        assert_eq!(first(&link), (PathBuf::from("/b.rs"), 1, 2));
    }

    /// A client past the handshake with a server offering `provider`, with
    /// `/x/a.ts` and `/x/b.ts` open. `cat` stands in for the server: what is
    /// sent comes back for `sent` to read, and the tests do the answering.
    fn client_offering(provider: Value) -> Client {
        let mut client = Client::spawn(Path::new("."), "cat").expect("cat");
        client.did_open(Path::new("/x/a.ts"), String::new(), 1);
        reply(
            &mut client,
            1,
            json!({"capabilities": {"diagnosticProvider": provider}}),
        );
        client.did_open(Path::new("/x/b.ts"), String::new(), 1);
        client
    }

    fn reply(client: &mut Client, id: i64, result: Value) -> Vec<(PathBuf, Vec<String>)> {
        receive(client, json!({"id": id, "result": result}))
    }

    /// Handle a message from the server; the diagnostics that came of it.
    fn receive(client: &mut Client, msg: Value) -> Vec<(PathBuf, Vec<String>)> {
        let mut events = Vec::new();
        client.handle(msg, &mut events);
        events
            .into_iter()
            .map(|e| match e {
                Event::Diagnostics(path, d) => (path, d.into_iter().map(|d| d.message).collect()),
                Event::Status(s) => panic!("said {s:?}"),
                _ => panic!("not diagnostics"),
            })
            .collect()
    }

    fn report(messages: &[&str]) -> Value {
        let items: Vec<Value> = messages
            .iter()
            .map(|m| json!({"range": {"start": {"line": 0, "character": 0}}, "message": m}))
            .collect();
        json!({"kind": "full", "resultId": messages.join(","), "items": items})
    }

    fn published(path: &str, messages: &[&str]) -> Value {
        json!({"method": "textDocument/publishDiagnostics", "params": {
            "uri": format!("file://{path}"), "diagnostics": report(messages)["items"]}})
    }

    /// The next message sent with `method`.
    fn sent(client: &Client, method: &str) -> Value {
        loop {
            let msg = client
                .rx
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("{method} was never sent"));
            if msg["method"] == method {
                return msg;
            }
        }
    }

    /// The pull in flight for `path`.
    fn asked(client: &Client, path: &str) -> Option<i64> {
        let file = client.pull.as_ref()?.files.get(Path::new(path))?;
        file.asked.map(|(id, _)| id)
    }

    #[test]
    fn pulled_diagnostics_arrive_update_and_clear() {
        let (a, b) = ("/x/a.ts", "/x/b.ts");
        let mut client =
            client_offering(json!({"identifier": "ts", "interFileDependencies": true}));
        client.pull_diagnostics();
        let request = sent(&client, "textDocument/diagnostic");
        assert_eq!(request["params"]["identifier"], "ts");
        assert!(request["params"].get("previousResultId").is_none());
        // Both files are asked about, the one opened before the handshake too.
        let id = asked(&client, a).unwrap();
        let other = asked(&client, b).unwrap();
        let got = reply(&mut client, id, report(&["bad", "worse"]));
        assert_eq!(got, [(a.into(), vec!["bad".into(), "worse".into()])]);
        assert_eq!(reply(&mut client, other, report(&[])), [(b.into(), vec![])]);
        // Nothing has changed, so there is nothing to ask.
        client.pull_diagnostics();
        assert_eq!(asked(&client, a), None);

        // An edit to one file asks about both again.
        client.did_change(Path::new(a), "x".into(), 2);
        client.pull_diagnostics();
        assert!(asked(&client, b).is_some());
        let id = asked(&client, a).unwrap();
        // "Unchanged" leaves what is shown alone…
        let unchanged = json!({"kind": "unchanged", "resultId": "bad,worse"});
        assert_eq!(reply(&mut client, id, unchanged), []);
        // …and an empty list, here after a save, clears it.
        client.did_save(Path::new(a));
        client.pull_diagnostics();
        let id = asked(&client, a).unwrap();
        assert_eq!(reply(&mut client, id, report(&[])), [(a.into(), vec![])]);
        client.shutdown();
    }

    #[test]
    fn a_pull_overtaken_by_an_edit_is_cancelled_or_ignored() {
        let a = "/x/a.ts";
        let mut client = client_offering(json!({"interFileDependencies": false}));
        client.pull_diagnostics();
        let first = asked(&client, a).unwrap();
        // Edited, and not asked again yet: the answer is about the old text.
        client.did_change(Path::new(a), "x".into(), 2);
        assert_eq!(reply(&mut client, first, report(&["old"])), []);
        client.pull_diagnostics();
        let second = asked(&client, a).unwrap();
        // Edited and asked again: the request in between is called off.
        client.did_change(Path::new(a), "xy".into(), 3);
        client.pull_diagnostics();
        let cancel = sent(&client, "$/cancelRequest");
        assert_eq!(cancel["params"]["id"], second);
        assert_eq!(reply(&mut client, second, report(&["old"])), []);
        let third = asked(&client, a).unwrap();
        let got = reply(&mut client, third, report(&["new"]));
        assert_eq!(got, [(a.into(), vec!["new".into()])]);
        // The next pull names that answer.
        client.did_change(Path::new(a), "z".into(), 4);
        client.pull_diagnostics();
        let last = loop {
            let msg = sent(&client, "textDocument/diagnostic");
            if msg["id"] == asked(&client, a).unwrap() {
                break msg;
            }
        };
        assert_eq!(last["params"]["previousResultId"], "new");
        client.shutdown();
    }

    #[test]
    fn a_failed_pull_is_quiet_and_retried_only_when_worth_it() {
        let a = "/x/a.ts";
        let mut client = client_offering(json!(true));
        for (error, again) in [
            (json!({"code": -32801, "message": "modified"}), true),
            (json!({"code": -32802, "message": "busy"}), true),
            (
                json!({"code": -32802, "data": {"retriggerRequest": false}}),
                false,
            ),
            (json!({"code": -32603, "message": "crashed"}), false),
        ] {
            client.did_change(Path::new(a), "x".into(), 2);
            client.pull_diagnostics();
            let id = asked(&client, a).unwrap();
            assert_eq!(receive(&mut client, json!({"id": id, "error": error})), []);
            // Not at once: a busy server isn't helped by being hammered.
            client.pull_diagnostics();
            assert_eq!(asked(&client, a), None, "{error}");
            let pull = client.pull.as_mut().unwrap();
            assert_eq!(pull.retry_at.take().is_some(), again, "{error}");
            client.pull_diagnostics();
            assert_eq!(asked(&client, a).is_some(), again, "{error}");
        }
        client.shutdown();
    }

    #[test]
    fn a_server_that_publishes_is_left_to_it() {
        let (a, b) = ("/x/a.ts", "/x/b.ts");
        let mut client = client_offering(json!({"interFileDependencies": true}));
        client.pull_diagnostics();
        let (first, second) = (asked(&client, a).unwrap(), asked(&client, b).unwrap());
        assert_eq!(reply(&mut client, first, report(&["pulled"])).len(), 1);
        // A file that isn't open (a tsconfig.json) settles nothing.
        let got = receive(&mut client, published("/x/tsconfig.json", &["option"]));
        assert_eq!(got, [("/x/tsconfig.json".into(), vec!["option".into()])]);
        assert!(client.pull.is_some());
        // One that is does: what was pulled goes, and the published list,
        // last, is what stands.
        let got = receive(&mut client, published(a, &["pushed"]));
        assert_eq!(got.last(), Some(&(a.into(), vec!["pushed".into()])));
        assert!(got.contains(&(a.into(), vec![])));
        assert_eq!(sent(&client, "$/cancelRequest")["params"]["id"], second);
        assert_eq!(reply(&mut client, second, report(&["late"])), []);
        // From here on it is never asked, and its updates pass straight through.
        client.did_change(Path::new(a), "x".into(), 2);
        client.pull_diagnostics();
        assert!(!client.pending.values().any(|tag| *tag == "diagnostics"));
        let got = receive(&mut client, published(a, &[]));
        assert_eq!(got, [(a.into(), vec![])]);
        client.shutdown();

        // One that doesn't offer to be asked never is.
        let mut client = client_offering(Value::Null);
        client.pull_diagnostics();
        assert!(!client.pending.values().any(|tag| *tag == "diagnostics"));
        let got = receive(&mut client, published(a, &["pushed"]));
        assert_eq!(got, [(a.into(), vec!["pushed".into()])]);
        client.shutdown();
    }

    #[test]
    fn server_errors_and_warnings_reach_the_user() {
        let mut client = Client::spawn(Path::new("."), "cat -u").expect("cat");
        let mut said = |msg: Value| {
            let mut events = Vec::new();
            client.handle(msg, &mut events);
            match events.pop() {
                Some(Event::Status(s)) => Some(s),
                _ => None,
            }
        };
        let show = |kind: u8| {
            json!({"method": "window/showMessage",
                "params": {"type": kind, "message": "no project\nsee the log"}})
        };
        assert_eq!(said(show(1)).as_deref(), Some("cat: no project"));
        assert_eq!(said(show(2)).as_deref(), Some("cat: no project"));
        assert_eq!(said(show(3)), None, "chatter");
        let mut question = show(1);
        question["method"] = json!("window/showMessageRequest");
        question["id"] = json!(7);
        assert_eq!(said(question).as_deref(), Some("cat: no project"));
        // It has an answer coming, or the server waits for one.
        let answer = loop {
            let msg = client.rx.recv_timeout(Duration::from_secs(10)).unwrap();
            if msg["id"] == 7 {
                break msg;
            }
        };
        assert_eq!(answer, json!({"jsonrpc": "2.0", "id": 7, "result": null}));
        client.shutdown();
    }

    #[test]
    fn every_builtin_extension_has_the_protocols_language_name() {
        for (ext, id) in [
            ("jsx", "javascriptreact"),
            ("mjs", "javascript"),
            ("cjs", "javascript"),
            ("mts", "typescript"),
            ("tsx", "typescriptreact"),
            ("hh", "cpp"),
            ("bash", "shellscript"),
            ("yml", "yaml"),
            ("htm", "html"),
            ("css", "css"),
        ] {
            assert_eq!(language_id(Path::new(&format!("a.{ext}"))), id);
        }
    }

    /// Declaring pull support is what makes other servers stop publishing.
    #[test]
    fn pull_support_is_not_declared() {
        let client = Client::spawn(Path::new("."), "cat").expect("cat");
        let capabilities = &sent(&client, "initialize")["params"]["capabilities"];
        assert!(capabilities["textDocument"]["publishDiagnostics"].is_object());
        assert!(capabilities["textDocument"].get("diagnostic").is_none());
        client.shutdown();
    }

    /// Both ways typescript-language-server 6 reports a TypeScript without a
    /// tsserver.js, and an error that is none of its business.
    #[test]
    fn a_missing_tsserver_says_how_to_recover() {
        let first_status = |error: &str| {
            let body =
                json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32603, "message": error}})
                    .to_string();
            let name = format!("crow-tsserver-{}-{}", std::process::id(), error.len());
            let reply = std::env::temp_dir().join(name);
            let frame = format!("Content-Length: {}\r\n\r\n{body}", body.len());
            std::fs::write(&reply, frame).unwrap();
            let command = format!("cat {}", reply.display());
            let mut client = Client::spawn(Path::new("."), &command).unwrap();
            client.did_open(Path::new("/x/a.mjs"), String::new(), 0);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let status = loop {
                let events = client.poll();
                if let Some(Event::Status(s)) = events.into_iter().next() {
                    break s;
                }
                assert!(std::time::Instant::now() < deadline, "no answer");
                std::thread::sleep(std::time::Duration::from_millis(5));
            };
            assert!(client.is_dead());
            client.shutdown();
            let _ = std::fs::remove_file(reply);
            status
        };
        for error in [
            "Request initialize failed with message: Could not find a valid TypeScript \
             installation. Please ensure that the \"typescript\" dependency is installed.",
            "The TypeScript of the workspace (TypeScript 7.0.2 at \"/x\") provides no \
             tsserver.js. No other valid TypeScript installation was found. Exiting.",
        ] {
            let status = first_status(error);
            assert!(status.contains("typescript@6"), "{status}");
            assert!(status.contains("mjs = \"tsc --lsp --stdio\""), "{status}");
            assert!(
                status.chars().count() <= 80,
                "cut off at 80 columns: {status}"
            );
        }
        assert_eq!(first_status("no such root"), "initialize: no such root");
    }

    #[test]
    #[ignore] // needs rust-analyzer on PATH; run with `cargo test -- --ignored`
    fn handshake_with_a_real_server() {
        let Some(mut client) = Client::spawn(Path::new("."), "rust-analyzer") else {
            return; // no server installed — nothing to verify
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < deadline && !client.ready {
            let _ = client.poll();
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(client.ready, "initialize handshake did not complete");
        client.shutdown();
    }

    /// rust-analyzer answers both decoration requests in the shapes the
    /// parsers expect. It may need a refresh once indexing is done, so the
    /// request is repeated until both answers have content.
    #[test]
    #[ignore] // needs rust-analyzer and cargo on PATH; run with `cargo test -- --ignored`
    fn decorations_arrive_from_rust_analyzer() {
        use std::time::{Duration, Instant};
        let dir = std::env::temp_dir().join(format!("crow-decor-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let file = dir.join("src/main.rs");
        let src = "struct Point;\nfn main() {\n    let n = 1 + 2;\n    let p = Point;\n}\n";
        std::fs::write(&file, src).unwrap();
        let Some(mut client) = Client::spawn(&dir, "rust-analyzer") else {
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline && !client.ready {
            let _ = client.poll();
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            client.can_decorate(),
            "rust-analyzer offers hints or tokens"
        );
        client.did_open(&file, src.to_string(), 0);
        let (mut hints, mut tokens) = (Vec::new(), Vec::new());
        let mut asked = Instant::now() - Duration::from_secs(10);
        while Instant::now() < deadline && (hints.is_empty() || tokens.is_empty()) {
            if asked.elapsed() > Duration::from_secs(2) {
                client.request_decorations(&file, 5);
                asked = Instant::now();
            }
            for event in client.poll() {
                match event {
                    Event::InlayHints(h) if !h.is_empty() => hints = h,
                    Event::SemanticTokens(t) if !t.is_empty() => tokens = t,
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            hints.iter().any(|h| h.0 == 2 && h.2.contains("i32")),
            "{hints:?}"
        );
        // `Point` on line 3 is a struct: group 5.
        assert!(tokens.iter().any(|t| t.0 == 3 && t.3 == 5), "{tokens:?}");
    }

    /// The Oxigen round trip: handshake, the `<` trigger the type list hangs
    /// off, and completions parsed back out of the response.
    #[test]
    #[ignore] // needs oxigen-lsp on PATH; run with `cargo test -- --ignored`
    fn oxigen_completions_arrive_from_its_server() {
        use std::time::{Duration, Instant};

        let dir = std::env::temp_dir().join("crow-oxigen-test");
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("probe.oxi");
        let src = "fun helper(a <int>) { a }\nx <\n";
        std::fs::write(&file, src).unwrap();

        let Some(mut client) = Client::spawn(&dir, "oxigen-lsp") else {
            return; // no server installed — nothing to verify
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline && !client.ready {
            let _ = client.poll();
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(client.ready, "initialize handshake did not complete");
        assert!(
            client.triggers_completion('<'),
            "the server advertises `<` as a completion trigger"
        );
        client.did_open(&file, src.to_string(), 0);
        client.request_position("completion", "textDocument/completion", &file, 1, 3);

        let mut items = None;
        while Instant::now() < deadline && items.is_none() {
            for event in client.poll() {
                if let Event::Completions(list, _) = event {
                    items = Some(completion_items(list).0);
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        client.shutdown();
        let items = items.expect("no completions arrived");
        assert!(
            items.iter().any(|item| item["label"] == "int"),
            "the type list should be offered after `<`: {items:?}"
        );
    }

    #[test]
    #[ignore] // needs rust-analyzer on PATH; run with `cargo test -- --ignored`
    fn definition_resolves_in_a_scratch_file() {
        use std::time::{Duration, Instant};

        // rust-analyzer only indexes real Cargo projects; make a minimal one.
        let dir = std::env::temp_dir().join("crow-lsp-test");
        let _ = std::fs::create_dir_all(dir.join("src"));
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"scratch\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let file = dir.join("src/main.rs");
        let src = "fn foo() {}\nfn main() { foo(); }\n";
        std::fs::write(&file, src).unwrap();

        let Some(mut client) = Client::spawn(&dir, "rust-analyzer") else {
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline && !client.ready {
            let _ = client.poll();
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(client.ready);
        client.did_open(&file, src.to_string(), 0);

        // The server may still be indexing; retry until it answers.
        let mut found = None;
        let mut last_ask = Instant::now() - Duration::from_secs(9);
        while Instant::now() < deadline && found.is_none() {
            if last_ask.elapsed() > Duration::from_secs(2) {
                last_ask = Instant::now();
                client.request_position("definition", "textDocument/definition", &file, 1, 13);
            }
            for event in client.poll() {
                if let Event::Locations("definition", mut locs) = event {
                    found = locs.pop().map(|l| (l.path, l.line));
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        client.shutdown();
        let (path, line) = found.expect("no definition arrived");
        assert_eq!(line, 0, "foo() is defined on line 0");
        assert!(path.ends_with("main.rs"));
    }

    #[test]
    fn signature_help_finds_the_active_parameter() {
        let by_label = json!({"signatures": [{"label": "fn f(a: i32, b: u8)",
            "parameters": [{"label": "a: i32"}, {"label": "b: u8"}]}], "activeParameter": 1});
        let (label, range) = parse_signature(&by_label).unwrap();
        assert_eq!(&label[range.unwrap().0..range.unwrap().1], "b: u8");
        let by_offset = json!({"signatures": [{"label": "f(x, y)",
            "parameters": [{"label": [2, 3]}, {"label": [5, 6]}], "activeParameter": 0}]});
        assert_eq!(parse_signature(&by_offset).unwrap().1, Some((2, 3)));
        assert!(parse_signature(&Value::Null).is_none());
    }

    #[test]
    fn symbols_flatten_with_depth_and_containers() {
        let tree = json!([{"name": "Foo", "kind": 23,
            "range": {"start": {"line": 0, "character": 0}},
            "selectionRange": {"start": {"line": 0, "character": 7}},
            "children": [{"name": "bar", "kind": 6,
                "selectionRange": {"start": {"line": 2, "character": 4}}}]}]);
        let syms = parse_symbols(&tree);
        assert_eq!(syms.len(), 2);
        assert_eq!(
            (syms[1].name.as_str(), syms[1].depth, syms[1].kind),
            ("bar", 1, "method")
        );
        assert_eq!(syms[1].container, "Foo");
        assert_eq!(syms[0].location.col, 7);
        let flat = json!([{"name": "main", "kind": 12, "containerName": "crate",
            "location": {"uri": "file:///a.rs", "range": {"start": {"line": 3, "character": 0}}}}]);
        let syms = parse_symbols(&flat);
        assert_eq!(syms[0].location.path, PathBuf::from("/a.rs"));
    }

    #[test]
    fn locations_parse_as_a_list() {
        let locs = json!([{"uri": "file:///a.rs", "range": {"start": {"line": 1, "character": 2}}},
            {"uri": "file:///b.rs", "range": {"start": {"line": 3, "character": 4}}}]);
        assert_eq!(parse_locations(&locs).len(), 2);
        assert!(parse_locations(&Value::Null).is_empty());
    }

    #[test]
    fn hover_skips_code_fences() {
        let h = json!({"contents": {"kind": "markdown", "value": "```rust\nfn foo()\n```"}});
        assert_eq!(hover_text(&h).unwrap(), "fn foo()");
    }
}

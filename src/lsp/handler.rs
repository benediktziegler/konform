//! LSP message dispatcher and all request / notification handlers.
//!
//! The main loop is **single-threaded and synchronous**.  Lint runs happen
//! inline in the loop; they are fast (~1–5 ms per file) so no worker pool is
//! needed at this stage.  A rayon worker pool can be wired in later once the
//! engine.rs refactor (plan §2) is complete.
//!
//! Diagnostics are **pull-based** (LSP 3.17 `textDocument/diagnostic`).
//! The client requests them when it needs them; the server runs the linter
//! on the in-memory source and returns results immediately.
//!
//! Additionally, diagnostics are **pushed** via `textDocument/publishDiagnostics`
//! after every `didOpen` and `didChange` so editors that don't support pull
//! diagnostics still receive results.

use super::convert::{
    byte_offset_to_lsp_pos, full_document_edit, lsp_pos_to_byte_offset, violation_to_diagnostic,
};
use super::session::Session;
use crate::engine::{run_check, run_fix, CheckInput};
use crate::rules::{
    merge_noqa, noqa_comments_apply, parse_noqa, FileContext, FixTarget, Rule, RuleDoc,
};
use crate::types::Violation;
use lsp_server::{Connection, Message, Notification, Request, Response};
use lsp_types::*;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

// ---------------------------------------------------------------------------
// Pending server-request tracking
// ---------------------------------------------------------------------------

/// Identifies the purpose of a server-initiated request awaiting a response.
#[derive(Debug, PartialEq, Eq)]
enum PendingKind {
    /// A `workspace/configuration` request sent after `workspace/didChangeConfiguration`.
    WorkspaceConfiguration,
    /// The `client/registerCapability` request for the config file watchers.
    RegisterWatchers,
}

/// Maps request IDs that the server sent to the client to their [`PendingKind`].
type PendingMap = HashMap<lsp_server::RequestId, PendingKind>;

// ---------------------------------------------------------------------------
// Server capabilities advertised at initialize
// ---------------------------------------------------------------------------

/// Run the `initialize` handshake, replying with our capabilities and
/// `serverInfo` (name + version, shown by editors such as Zed). Returns the
/// client's `InitializeParams` as raw JSON.
pub fn initialize(connection: &Connection) -> Result<serde_json::Value, lsp_server::ProtocolError> {
    let (id, params) = connection.initialize_start()?;
    let result = InitializeResult {
        capabilities: server_capabilities(),
        server_info: Some(ServerInfo {
            name: "konform".to_string(),
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
        }),
    };
    let result = serde_json::to_value(result).expect("InitializeResult must be serializable");
    connection.initialize_finish(id, result)?;
    Ok(params)
}

/// Build the [`ServerCapabilities`] advertised during the `initialize` handshake.
pub fn server_capabilities() -> ServerCapabilities {
    ServerCapabilities {
        // Incremental sync: client sends only the changed ranges on didChange.
        text_document_sync: Some(TextDocumentSyncCapability::Options(
            TextDocumentSyncOptions {
                open_close: Some(true),
                change: Some(TextDocumentSyncKind::INCREMENTAL),
                save: Some(TextDocumentSyncSaveOptions::Supported(true)),
                ..Default::default()
            },
        )),

        // Pull diagnostics (LSP 3.17).  Editors that don't support pull
        // will still get push diagnostics via publishDiagnostics below.
        diagnostic_provider: Some(DiagnosticServerCapabilities::Options(DiagnosticOptions {
            identifier: Some("konform".into()),
            inter_file_dependencies: false,
            workspace_diagnostics: false,
            work_done_progress_options: Default::default(),
        })),

        // Code actions: quick-fix per violation + two fix-all tiers (safe,
        // and safe+unsafe -- mirroring Ruff's fix-safety split).
        code_action_provider: Some(CodeActionProviderCapability::Options(CodeActionOptions {
            code_action_kinds: Some(vec![
                CodeActionKind::QUICKFIX,
                CodeActionKind::new("source.fixAll.konform"),
                CodeActionKind::new("source.fixAll.konform.unsafe"),
            ]),
            resolve_provider: Some(false),
            work_done_progress_options: Default::default(),
        })),

        // Rule docs when hovering a code in a `# noqa` comment.
        hover_provider: Some(HoverProviderCapability::Simple(true)),

        // Whole-document and range formatting (runs every enabled fixer).
        document_formatting_provider: Some(OneOf::Left(true)),
        document_range_formatting_provider: Some(OneOf::Left(true)),

        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Main loop
// ---------------------------------------------------------------------------

/// Process LSP messages until the client sends `shutdown` + `exit`.
pub fn main_loop(connection: Connection, session: Arc<RwLock<Session>>) {
    let mut pending: PendingMap = HashMap::new();
    // Counter for IDs on outgoing server-initiated requests.  Starts at 1
    // and increments monotonically; distinct from client-request IDs which
    // are managed by the client.
    let mut next_id: u32 = 1;

    // `Connection::initialize` already consumed the client's `initialized`
    // notification, so the post-handshake work happens here.
    let (config, client_watches_files) = {
        let sess = session.read().unwrap();
        (Arc::clone(&sess.config), sess.client_watches_files)
    };
    register_watchers(&connection, &config, client_watches_files, &mut pending);
    // When the editor cannot watch files for us, watch them ourselves.
    let mut fallback_watcher = if client_watches_files {
        None
    } else {
        start_fallback_watcher(&connection, &session)
    };
    let notices = std::mem::take(&mut session.write().unwrap().notices);
    for notice in notices {
        show_message(&connection, MessageType::WARNING, notice);
    }
    show_config_errors(&connection, &session);
    show_probe_problem(&connection, &session);

    // Documents edited since their diagnostics were last published. While
    // typing, edits arrive faster than a lint takes: linting only once the
    // queue is drained skips the versions that are already outdated.
    let mut stale: Vec<Uri> = Vec::new();

    loop {
        let msg = match connection.receiver.try_recv() {
            Ok(msg) => msg,
            // Nothing queued (or the client is gone): publish, then wait.
            Err(_) => {
                flush_stale(&connection, &session, &mut stale);
                let never = crossbeam_channel::never();
                let changes = fallback_watcher.as_ref().map_or(&never, |w| w.changes());
                crossbeam_channel::select! {
                    recv(connection.receiver) -> msg => match msg {
                        Ok(msg) => msg,
                        Err(_) => return,
                    },
                    recv(changes) -> _ => {
                        // One save fires several events (create, write,
                        // rename): wait for them to settle, then reload once.
                        while changes
                            .recv_timeout(std::time::Duration::from_millis(50))
                            .is_ok()
                        {}
                        reload_and_relint(&connection, &session);
                        // The reload may name other pattern files to watch.
                        fallback_watcher = start_fallback_watcher(&connection, &session);
                        continue;
                    }
                }
            }
        };
        match msg {
            Message::Request(req) => {
                // Requests (code actions among them) read the published
                // diagnostics, so bring those up to date first.
                flush_stale(&connection, &session, &mut stale);
                // handle_shutdown sends the shutdown response and returns true
                // when the client has requested shutdown.
                if connection.handle_shutdown(&req).unwrap_or(false) {
                    return;
                }
                handle_request(&connection, &session, req);
            }
            Message::Notification(notif) => {
                handle_notification(
                    &connection,
                    &session,
                    notif,
                    &mut pending,
                    &mut next_id,
                    &mut stale,
                );
            }
            Message::Response(resp) => {
                // Dispatch to the registered handler if we sent this request.
                let kind = pending.remove(&resp.id);
                if kind == Some(PendingKind::RegisterWatchers) {
                    // The editor refused to watch the config files.
                    if resp.response_result.is_err() && fallback_watcher.is_none() {
                        fallback_watcher = start_fallback_watcher(&connection, &session);
                    }
                } else if let Some(kind) = kind {
                    handle_pending_response(
                        kind,
                        resp.response_result
                            .clone()
                            .unwrap_or(serde_json::Value::Null),
                        &connection,
                        &session,
                    );
                }
                // Responses to other server-initiated requests are discarded.
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Request dispatch
// ---------------------------------------------------------------------------

fn handle_request(connection: &Connection, session: &Arc<RwLock<Session>>, req: Request) {
    let id = req.id.clone();
    let method = req.method.as_str();

    let result: anyhow::Result<serde_json::Value> = match method {
        "textDocument/diagnostic" => handle_diagnostic(session, req.params),
        "textDocument/codeAction" => handle_code_action(session, req.params),
        "textDocument/hover" => handle_hover(session, req.params),
        "textDocument/formatting" => handle_formatting(session, req.params),
        "textDocument/rangeFormatting" => handle_range_formatting(session, req.params),
        _ => {
            // Unknown request: send MethodNotFound.
            let resp = Response::new_err(
                id,
                lsp_server::ErrorCode::MethodNotFound as i32,
                format!("method not found: {method}"),
            );
            connection.sender.send(Message::Response(resp)).ok();
            return;
        }
    };

    let resp = match result {
        Ok(v) => Response::new_ok(id, v),
        Err(e) => Response::new_err(
            id,
            lsp_server::ErrorCode::InternalError as i32,
            e.to_string(),
        ),
    };
    connection.sender.send(Message::Response(resp)).ok();
}

// ---------------------------------------------------------------------------
// Request handlers
// ---------------------------------------------------------------------------

/// `textDocument/diagnostic`: pull-model diagnostics (LSP 3.17).
fn handle_diagnostic(
    session: &Arc<RwLock<Session>>,
    params: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let params: DocumentDiagnosticParams = serde_json::from_value(params)?;
    let uri = &params.text_document.uri;

    let (violations, lsp_diags) = run_diagnostics(session, uri);

    // Cache violations for codeAction.
    session.write().unwrap().set_diagnostics(uri, violations);

    let report = DocumentDiagnosticReport::Full(RelatedFullDocumentDiagnosticReport {
        related_documents: None,
        full_document_diagnostic_report: FullDocumentDiagnosticReport {
            result_id: None,
            items: lsp_diags,
        },
    });
    Ok(serde_json::to_value(report)?)
}

/// `textDocument/codeAction`: return fix actions for violations in range.
///
/// Offers three tiers of code action, filtered by `context.only`:
/// 1. **Per-violation quick-fix** (`quickfix`, preferred): for each fixable
///    [`Violation`] whose source line intersects the requested range, a
///    minimal edit fixing *only that violation* via [`violation_fix_edit`].
/// 2. **"Fix All" (safe)** (`source.fixAll.konform`): runs the fixer over
///    only *safe* fixes ([`Rule::is_unsafe_fix`] == `false`) on the whole
///    document and replaces it with a single full-document [`TextEdit`].
/// 3. **"Fix All (safe + unsafe)"** (`source.fixAll.konform.unsafe`): same
///    as above but also applies unsafe fixes (e.g. KIS002). Only offered
///    when it would actually change something beyond the safe-only fix, so
///    editors don't show a redundant duplicate action.
fn handle_code_action(
    session: &Arc<RwLock<Session>>,
    params: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let params: CodeActionParams = serde_json::from_value(params)?;
    let uri = &params.text_document.uri;

    // Grab everything we need from the session in a single critical section
    // so we don't hold the lock during expensive fix computations.
    let (source, config, rules, cached_violations) = {
        let sess = session.read().unwrap();
        let source = match sess.source(uri) {
            Some(s) => s.to_owned(),
            None => return Ok(serde_json::json!([])),
        };
        let violations = sess.diagnostics(uri).to_vec();
        (
            source,
            Arc::clone(&sess.config),
            Arc::clone(&sess.rules),
            violations,
        )
    };

    let path = super::session::uri_file_path(uri);
    let mut actions: Vec<CodeActionOrCommand> = Vec::new();

    // Honour `context.only` (e.g. `["source.fixAll"]` on save, or
    // `["quickfix"]` from the lightbulb): kinds are hierarchical, so a
    // requested `source.fixAll` also admits `source.fixAll.konform`.
    let only = params.context.only.clone();
    let wants = |kind: &CodeActionKind| {
        only.as_ref().is_none_or(|kinds| {
            kinds.iter().any(|k| {
                let (k, kind) = (k.as_str(), kind.as_str());
                kind == k || kind.starts_with(&format!("{k}."))
            })
        })
    };

    // ── Tier 1: per-violation quick-fix ───────────────────────────────────
    // Listed first and marked preferred so editors surface the fix for the
    // violation under the cursor ahead of the document-wide fix-all.
    let req_range = params.range;
    let quickfix_candidates: &[Violation] = if wants(&CodeActionKind::QUICKFIX) {
        &cached_violations
    } else {
        &[]
    };
    for violation in quickfix_candidates {
        if !violation.fixable {
            continue;
        }
        let viol_line = violation.line.saturating_sub(1) as u32;
        if viol_line < req_range.start.line || viol_line > req_range.end.line {
            continue;
        }
        let diag = violation_to_diagnostic(violation);
        let title = format!(
            "Konform: Fix {} [{}]",
            rule_name(&rules, &violation.rule),
            violation.rule
        );
        if let Some(fix_edits) = violation_fix_edit(&path, &source, violation, &rules, &config) {
            #[allow(clippy::mutable_key_type)]
            let mut changes = HashMap::new();
            changes.insert(uri.clone(), fix_edits);
            actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                title,
                kind: Some(CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![diag]),
                edit: Some(WorkspaceEdit {
                    changes: Some(changes),
                    document_changes: None,
                    change_annotations: None,
                }),
                is_preferred: Some(true),
                ..Default::default()
            }));
        }
    }

    // ── Per-violation "disable for this line" ─────────────────────────────
    // After the fixes, so a real fix stays the first suggestion.
    let mut offered: Vec<(usize, &str)> = Vec::new();
    for violation in quickfix_candidates {
        let viol_line = violation.line.saturating_sub(1) as u32;
        if viol_line < req_range.start.line
            || viol_line > req_range.end.line
            || offered.contains(&(violation.line, violation.rule.as_str()))
        {
            continue;
        }
        offered.push((violation.line, violation.rule.as_str()));
        if let Some(edit) = noqa_line_edit(&source, violation) {
            #[allow(clippy::mutable_key_type)]
            let mut changes = HashMap::new();
            changes.insert(uri.clone(), vec![edit]);
            actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                title: format!("Konform: Disable {} for this line", violation.rule),
                kind: Some(CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![violation_to_diagnostic(violation)]),
                edit: Some(WorkspaceEdit {
                    changes: Some(changes),
                    document_changes: None,
                    change_annotations: None,
                }),
                is_preferred: Some(false),
                ..Default::default()
            }));
        }
    }

    // ── Tier 2: "Fix All" (safe) ──────────────────────────────────────────
    let fix_all_kind = CodeActionKind::new("source.fixAll.konform");
    let safe_fixed = if wants(&fix_all_kind) {
        run_fix(&CheckInput::new(&path, &source), &rules, &config, false)
            .ok()
            .flatten()
    } else {
        None
    };
    if let Some(fixed) = &safe_fixed {
        push_fix_all_action(
            &mut actions,
            uri,
            &source,
            fixed,
            "Konform: Fix all auto-fixable problems",
            fix_all_kind.clone(),
        );
    }

    // ── Tier 3: "Fix All" (safe + unsafe) ─────────────────────────────────
    // Editor-driven fixes are explicit, reviewable actions on an open
    // document -- unlike a bulk CLI `--fix` run over a whole repo -- so this
    // tier is offered regardless of `--unsafe-fixes`, mirroring how the
    // per-violation quickfix below always allows unsafe fixes too. It's a
    // separate, clearly-labelled action rather than folded into Tier 2 so
    // users can opt into unsafe fixes explicitly, as Ruff does.
    let fix_all_unsafe_kind = CodeActionKind::new("source.fixAll.konform.unsafe");
    let unsafe_fixed = if wants(&fix_all_unsafe_kind) {
        run_fix(&CheckInput::new(&path, &source), &rules, &config, true)
            .ok()
            .flatten()
    } else {
        None
    };
    // Only offer this tier when it differs from the safe-only result (or
    // when the safe-only tier wasn't offered/found anything), so editors
    // don't show a redundant duplicate "fix all" action when no rule with
    // an unsafe fix actually applies here.
    if let Some(fixed) = &unsafe_fixed {
        if safe_fixed.as_deref() != Some(fixed.as_str()) {
            push_fix_all_action(
                &mut actions,
                uri,
                &source,
                fixed,
                "Konform: Fix all problems (including unsafe fixes)",
                fix_all_unsafe_kind,
            );
        }
    }

    Ok(serde_json::to_value(actions)?)
}

/// Push a document-wide "fix all" [`CodeAction`] that replaces `source` with
/// `fixed` in its entirety.
fn push_fix_all_action(
    actions: &mut Vec<CodeActionOrCommand>,
    uri: &Uri,
    source: &str,
    fixed: &str,
    title: &str,
    kind: CodeActionKind,
) {
    let edit = full_document_edit(source, fixed);
    // lsp_types::Uri uses fluent-uri internally; clippy flags it as a
    // "mutable key type" but it is structurally immutable once created.
    #[allow(clippy::mutable_key_type)]
    let mut changes = HashMap::new();
    changes.insert(uri.clone(), vec![edit]);
    actions.push(CodeActionOrCommand::CodeAction(CodeAction {
        title: title.to_owned(),
        kind: Some(kind),
        edit: Some(WorkspaceEdit {
            changes: Some(changes),
            document_changes: None,
            change_annotations: None,
        }),
        is_preferred: Some(false),
        ..Default::default()
    }));
}

/// Human-readable name of the rule that reports `code`. KPT violations carry
/// user-defined pattern ids (e.g. `KPT901`), so fall back to a category match.
fn rule_name<'a>(rules: &'a [Box<dyn Rule>], code: &'a str) -> &'a str {
    rules
        .iter()
        .find(|r| r.code() == code)
        .or_else(|| rules.iter().find(|r| code.starts_with(r.category())))
        .map_or(code, |r| r.name())
}

/// The edit adding `# noqa: CODE` for `violation` to its line (merged into an
/// existing `# noqa`), or `None` when that can't help: KNQ rules ignore
/// `# noqa`, a bare `# noqa` already covers everything, and a line ending
/// inside a multi-line string can't take a comment.
fn noqa_line_edit(source: &str, violation: &Violation) -> Option<TextEdit> {
    if violation.rule.starts_with("KNQ") {
        return None;
    }
    let idx = violation.line.checked_sub(1)?;
    let line = source.lines().nth(idx)?;
    let codes = std::collections::BTreeSet::from([violation.rule.clone()]);
    let mut changed = false;
    let new_line = merge_noqa(line, &codes, None, &mut changed);
    if !changed {
        return None;
    }
    // The new text must be a real comment that suppresses the code, not
    // text inside a string literal, and must not break the file.
    let mut lines: Vec<&str> = source.lines().collect();
    lines[idx] = &new_line;
    let after = FileContext::from_source("x.py".into(), lines.join("\n"));
    let before = FileContext::from_source("x.py".into(), source.to_owned());
    if !noqa_comments_apply(&before, &after, [(idx, &codes)]) {
        return None;
    }
    let line_no = idx as u32;
    Some(TextEdit {
        range: Range {
            start: Position::new(line_no, 0),
            end: byte_offset_to_lsp_pos(source, line_start(source, idx) + line.len()),
        },
        new_text: new_line,
    })
}

/// Byte offset of the start of 0-based line `idx`.
fn line_start(source: &str, idx: usize) -> usize {
    source.split_inclusive('\n').take(idx).map(str::len).sum()
}

/// `textDocument/hover`: on a code in a `# noqa` comment, show that rule's
/// documentation (or, for a prefix like `KIS`, the rules it covers).
fn handle_hover(
    session: &Arc<RwLock<Session>>,
    params: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let params: HoverParams = serde_json::from_value(params)?;
    let pos = params.text_document_position_params.position;
    let uri = &params.text_document_position_params.text_document.uri;
    let (source, config, rules) = {
        let sess = session.read().unwrap();
        let Some(source) = sess.source(uri) else {
            return Ok(serde_json::Value::Null);
        };
        (
            source.to_owned(),
            Arc::clone(&sess.config),
            Arc::clone(&sess.rules),
        )
    };
    let hover = noqa_hover(&source, pos, &config, &rules);
    Ok(serde_json::to_value(hover)?)
}

/// The hover for position `pos` in `source`, if it is on a `# noqa` code.
fn noqa_hover(
    source: &str,
    pos: Position,
    config: &crate::config::Config,
    rules: &[Box<dyn Rule>],
) -> Option<Hover> {
    let idx = pos.line as usize;
    let line = source.lines().nth(idx)?;
    let start = line_start(source, idx);
    let col = lsp_pos_to_byte_offset(source, pos).checked_sub(start)?;
    let noqa = parse_noqa(line)?;
    let code = noqa.codes?.into_iter().find(|c| {
        let from = c.as_ptr() as usize - line.as_ptr() as usize;
        (from..=from + c.len()).contains(&col)
    })?;
    let from = code.as_ptr() as usize - line.as_ptr() as usize;

    let target = config
        .lint
        .noqa_aliases
        .get(code)
        .map_or(code, String::as_str);
    let docs: Vec<RuleDoc> = rules
        .iter()
        .flat_map(|r| r.catalog(config.rule_config(r.config_name())))
        .collect();
    let markdown = match docs.iter().find(|d| d.code == target) {
        Some(doc) => doc.explain.clone(),
        None => {
            let covered: Vec<String> = docs
                .iter()
                .filter(|d| d.code.starts_with(target))
                .map(|d| format!("- **{}**: {}", d.code, d.description))
                .collect();
            if covered.is_empty() {
                return None; // another tool's code
            }
            format!("`{code}` covers:\n\n{}", covered.join("\n"))
        }
    };
    let markdown = if target == code {
        markdown
    } else {
        format!("`{code}` is an alias for `{target}`.\n\n{markdown}")
    };
    Some(Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value: markdown,
        }),
        range: Some(Range {
            start: byte_offset_to_lsp_pos(source, start + from),
            end: byte_offset_to_lsp_pos(source, start + from + code.len()),
        }),
    })
}

/// Build the [`TextEdit`]s that fix exactly `violation` and nothing else.
///
/// Runs the fixer with a [`FixTarget`] naming this violation, then diffs the
/// result line-by-line. *Every* hunk is returned: a KIS001 fix touches
/// several places at once (import removal, new import insertion, usage
/// renames), and dropping any of them would leave the file broken.
///
/// `path` must be the real document path so path-scoped KPT patterns apply.
/// Returns `None` when the fixer produces no change.
fn violation_fix_edit(
    path: &std::path::Path,
    source: &str,
    violation: &Violation,
    rules: &[Box<dyn Rule>],
    config: &crate::config::Config,
) -> Option<Vec<TextEdit>> {
    let mut input = CheckInput::new(path, source);
    input.fix_target = Some(FixTarget {
        rule: violation.rule.clone(),
        line: violation.line,
        col: violation.col,
    });
    // See the "Fix All" comment above: LSP fixes are explicit per-violation
    // (or per-document) user actions, so unsafe fixes are always allowed.
    let fixed = run_fix(&input, rules, config, true).ok()??;
    let edits = line_diff_edits(source, &fixed);
    (!edits.is_empty()).then_some(edits)
}

/// Minimal line-granular [`TextEdit`]s turning `source` into `fixed`.
fn line_diff_edits(source: &str, fixed: &str) -> Vec<TextEdit> {
    use similar::{DiffTag, TextDiff};

    // Merge each run of adjacent non-equal ops into one hunk of
    // (old line range, new line range) so no two edits touch. A pure insert
    // has an empty old range and so becomes a zero-width edit instead of
    // overwriting the following line.
    let diff = TextDiff::from_lines(source, fixed);
    let mut hunks: Vec<(std::ops::Range<usize>, std::ops::Range<usize>)> = Vec::new();
    let mut prev_equal = true;
    for op in diff.ops() {
        if op.tag() == DiffTag::Equal {
            prev_equal = true;
            continue;
        }
        match hunks.last_mut() {
            Some((old, new)) if !prev_equal => {
                old.end = op.old_range().end;
                new.end = op.new_range().end;
            }
            _ => hunks.push((op.old_range(), op.new_range())),
        }
        prev_equal = false;
    }

    // `from_lines` tokenizes exactly like `split_inclusive('\n')`.
    let new_lines: Vec<&str> = fixed.split_inclusive('\n').collect();
    let line_start = |line: usize| Position {
        line: line as u32,
        character: 0,
    };
    hunks
        .into_iter()
        .map(|(old, new)| TextEdit {
            range: Range {
                start: line_start(old.start),
                end: line_start(old.end),
            },
            new_text: new_lines[new].concat(),
        })
        .collect()
}

/// `textDocument/formatting`: apply all fixable violations to the whole document.
fn handle_formatting(
    session: &Arc<RwLock<Session>>,
    params: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let params: DocumentFormattingParams = serde_json::from_value(params)?;
    let uri = &params.text_document.uri;

    let sess = session.read().unwrap();
    if sess.is_excluded(uri) {
        return Ok(serde_json::Value::Null);
    }
    let source = match sess.source(uri) {
        Some(s) => s.to_owned(),
        None => return Ok(serde_json::Value::Null),
    };
    let config = Arc::clone(&sess.config);
    let rules = Arc::clone(&sess.rules);
    drop(sess);

    let path = super::session::uri_file_path(uri);
    let fix_input = CheckInput::new(&path, &source);
    // Formatting-on-save is also an explicit, reviewable editor action.
    let edits: Vec<TextEdit> = match run_fix(&fix_input, &rules, &config, true) {
        Ok(Some(fixed)) => vec![full_document_edit(&source, &fixed)],
        _ => vec![],
    };
    Ok(serde_json::to_value(edits)?)
}

/// `textDocument/rangeFormatting`: currently delegates to full-document formatting.
///
/// A range-aware implementation would run the fixer and filter edits to the
/// requested range. For now, full formatting is correct (the fixer is
/// idempotent and only touches import lines).
fn handle_range_formatting(
    session: &Arc<RwLock<Session>>,
    params: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let params: DocumentRangeFormattingParams = serde_json::from_value(params)?;
    // Delegate to full-document formatting.
    handle_formatting(
        session,
        serde_json::to_value(DocumentFormattingParams {
            text_document: params.text_document,
            options: params.options,
            work_done_progress_params: Default::default(),
        })?,
    )
}

// ---------------------------------------------------------------------------
// Notification dispatch
// ---------------------------------------------------------------------------

/// Publish diagnostics for every document in `stale`, then clear it.
fn flush_stale(connection: &Connection, session: &Arc<RwLock<Session>>, stale: &mut Vec<Uri>) {
    for uri in stale.drain(..) {
        push_diagnostics(connection, session, &uri);
    }
}

fn handle_notification(
    connection: &Connection,
    session: &Arc<RwLock<Session>>,
    notif: Notification,
    pending: &mut PendingMap,
    next_id: &mut u32,
    stale: &mut Vec<Uri>,
) {
    match notif.method.as_str() {
        "textDocument/didOpen" => {
            if let Ok(p) = serde_json::from_value::<DidOpenTextDocumentParams>(notif.params) {
                let uri = p.text_document.uri.clone();
                let version = p.text_document.version;
                let text = p.text_document.text.clone();
                session.write().unwrap().open(uri.clone(), version, text);
                push_diagnostics(connection, session, &uri);
            }
        }
        "textDocument/didChange" => {
            if let Ok(p) = serde_json::from_value::<DidChangeTextDocumentParams>(notif.params) {
                let uri = p.text_document.uri.clone();
                let version = p.text_document.version;
                session
                    .write()
                    .unwrap()
                    .update(&uri, version, p.content_changes);
                // Published by `main_loop` once no newer message is queued.
                if !stale.contains(&uri) {
                    stale.push(uri);
                }
            }
        }
        "textDocument/didClose" => {
            if let Ok(p) = serde_json::from_value::<DidCloseTextDocumentParams>(notif.params) {
                stale.retain(|uri| *uri != p.text_document.uri);
                session.write().unwrap().close(&p.text_document.uri);
                // Clear diagnostics in the editor when the file is closed.
                publish_empty_diagnostics(connection, &p.text_document.uri);
            }
        }
        "textDocument/didSave" => {
            // Re-lint on save (picks up any changes made outside the editor).
            if let Ok(p) = serde_json::from_value::<DidSaveTextDocumentParams>(notif.params) {
                push_diagnostics(connection, session, &p.text_document.uri);
            }
        }
        "workspace/didChangeWatchedFiles" => reload_and_relint(connection, session),
        "workspace/didChangeConfiguration" => {
            // The editor signals that its settings have changed.  Send a
            // workspace/configuration request to fetch the current "konform"
            // section, then apply the returned settings and re-lint.
            let id = lsp_server::RequestId::from(*next_id as i32);
            *next_id += 1;
            let params = serde_json::json!({
                "items": [{"section": "konform"}]
            });
            let req = Request {
                id: id.clone(),
                method: "workspace/configuration".to_owned(),
                params,
            };
            connection.sender.send(Message::Request(req)).ok();
            pending.insert(id, PendingKind::WorkspaceConfiguration);
        }
        _ => {} // unknown notification: ignore
    }
}

// ---------------------------------------------------------------------------
// Pending-response handler
// ---------------------------------------------------------------------------

/// Process the client's response to a server-initiated [`workspace/configuration`] request.
///
/// Called from `main_loop` when a [`Message::Response`] arrives whose ID
/// is registered in the pending map as [`PendingKind::WorkspaceConfiguration`].
fn handle_pending_response(
    kind: PendingKind,
    result: serde_json::Value,
    connection: &Connection,
    session: &Arc<RwLock<Session>>,
) {
    match kind {
        // Handled in `main_loop`, which owns the fallback watcher.
        PendingKind::RegisterWatchers => {}
        PendingKind::WorkspaceConfiguration => {
            // The result is an array with one element per requested item.
            // We requested one item ({"section": "konform"}), so result[0]
            // holds the konform settings object (or null/absent if unsupported).
            let settings = result
                .as_array()
                .and_then(|a| a.first())
                .cloned()
                .unwrap_or(serde_json::Value::Null);

            if !settings.is_object() {
                // Client returned null or an empty array: nothing to apply.
                return;
            }

            session.write().unwrap().apply_editor_settings(&settings);

            // Re-lint all open documents with the updated settings.
            let uris: Vec<Uri> = session.read().unwrap().documents.keys().cloned().collect();
            for uri in uris {
                push_diagnostics(connection, session, &uri);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Diagnostics helpers
// ---------------------------------------------------------------------------

/// Run the linter on the in-memory source of `uri` and return
/// `(violations, lsp_diagnostics)`.
fn run_diagnostics(
    session: &Arc<RwLock<Session>>,
    uri: &Uri,
) -> (Vec<Violation>, Vec<lsp_types::Diagnostic>) {
    let sess = session.read().unwrap();
    if sess.is_excluded(uri) {
        return (vec![], vec![]);
    }
    let source = match sess.source(uri) {
        Some(s) => s.to_owned(),
        None => return (vec![], vec![]),
    };
    let config = Arc::clone(&sess.config);
    let rules = Arc::clone(&sess.rules);
    drop(sess);

    let path = super::session::uri_file_path(uri);
    let input = CheckInput::new(&path, &source);
    let violations: Vec<Violation> = run_check(&input, &rules, &config);
    let lsp_diags = violations.iter().map(violation_to_diagnostic).collect();
    (violations, lsp_diags)
}

/// Compute diagnostics and push them via `textDocument/publishDiagnostics`.
fn push_diagnostics(connection: &Connection, session: &Arc<RwLock<Session>>, uri: &Uri) {
    let (violations, lsp_diags) = run_diagnostics(session, uri);
    session.write().unwrap().set_diagnostics(uri, violations);

    let params = PublishDiagnosticsParams {
        uri: uri.clone(),
        diagnostics: lsp_diags,
        version: None,
    };
    let notif = Notification::new("textDocument/publishDiagnostics".to_owned(), params);
    connection.sender.send(Message::Notification(notif)).ok();
}

/// Tell the user about invalid rule configuration with a single
/// `window/showMessage`. The valid rules keep running, so this is a warning,
/// not a fatal error as on the CLI.
fn show_config_errors(connection: &Connection, session: &Arc<RwLock<Session>>) {
    let errors = session.read().unwrap().config_errors();
    if errors.is_empty() {
        return;
    }
    let message = format!(
        "konform: {} configuration problem(s):\n{}",
        errors.len(),
        errors.join("\n")
    );
    show_message(connection, MessageType::WARNING, message);
}

/// Warn when the configured Python interpreter cannot be run.
fn show_probe_problem(connection: &Connection, session: &Arc<RwLock<Session>>) {
    let problem = session.read().unwrap().probe_problem();
    if let Some(message) = problem {
        show_message(connection, MessageType::WARNING, message);
    }
}

fn show_message(connection: &Connection, typ: MessageType, message: String) {
    let params = ShowMessageParams { typ, message };
    let notif = Notification::new("window/showMessage".to_owned(), params);
    connection.sender.send(Message::Notification(notif)).ok();
}

/// Send an empty `textDocument/publishDiagnostics` to clear editor decorations.
fn publish_empty_diagnostics(connection: &Connection, uri: &Uri) {
    let params = PublishDiagnosticsParams {
        uri: uri.clone(),
        diagnostics: vec![],
        version: None,
    };
    let notif = Notification::new("textDocument/publishDiagnostics".to_owned(), params);
    connection.sender.send(Message::Notification(notif)).ok();
}

#[cfg(test)]
mod tests;

/// Glob patterns of every file whose change must reload the session:
/// the config files, auto-discovered pattern files, and the configured
/// `rules_file` (if any).
fn watch_globs(config: &crate::config::Config) -> Vec<String> {
    let mut globs: Vec<String> = [
        "**/pyproject.toml",
        "**/konform.toml",
        "**/konform_patterns.toml",
        "**/konform_patterns.yaml",
        "**/konform_rules.toml",
    ]
    .map(String::from)
    .to_vec();

    for rule in ["user-defined-patterns", "structural-rules"] {
        // `rules-file` is shared into both rules' own `rules_file` on load.
        let rules_file = config
            .rule_config(rule)
            .get("rules_file")
            .and_then(|v| v.as_str());
        if let Some(file) = rules_file {
            let rel = file.trim_start_matches("./");
            let glob = if std::path::Path::new(rel).is_absolute() {
                rel.to_owned()
            } else {
                format!("**/{rel}")
            };
            if !globs.contains(&glob) {
                globs.push(glob);
            }
        }
    }
    // Files pulled in through `extend` may live outside the workspace.
    for file in &config.extends {
        let glob = file.to_string_lossy().into_owned();
        if !globs.contains(&glob) {
            globs.push(glob);
        }
    }
    globs
}

/// A config file changed: reload it and re-lint all open documents.
///
/// Rebuilding the module probe runs the Python interpreter, so the slow part
/// runs without the lock (requests keep being served by the old state
/// meanwhile) and only the swap happens under it.
fn reload_and_relint(connection: &Connection, session: &Arc<RwLock<Session>>) {
    let snapshot = session.read().unwrap().reload_snapshot();
    let prepared = snapshot.prepare();
    let uris: Vec<Uri> = {
        let mut sess = session.write().unwrap();
        sess.apply_reload(prepared);
        // Collect open document URIs (can't borrow sess while pushing diags).
        sess.documents.keys().cloned().collect()
    };
    show_config_errors(connection, session);
    show_probe_problem(connection, session);
    for uri in uris {
        push_diagnostics(connection, session, &uri);
    }
}

/// Watch the config and pattern files from the server, for editors that
/// cannot watch them for us. Tells the user when that fails too.
fn start_fallback_watcher(
    connection: &Connection,
    session: &Arc<RwLock<Session>>,
) -> Option<super::watch::ConfigWatcher> {
    let (root, globs) = {
        let sess = session.read().unwrap();
        (sess.root.clone(), watch_globs(&sess.config))
    };
    match super::watch::ConfigWatcher::start(&root, &globs) {
        Ok(watcher) => Some(watcher),
        Err(e) => {
            show_message(
                connection,
                MessageType::WARNING,
                format!(
                    "konform: cannot watch the config files ({e}); restart the server \
                     after changing them."
                ),
            );
            None
        }
    }
}

/// Dynamically register file watchers for the config and pattern files
/// (see [`watch_globs`]) and opt-in to `workspace/didChangeConfiguration`
/// notifications after the server is initialized.
///
/// The file watchers are left out when the client said it cannot register
/// them (`client_watches_files`); the server watches the files itself then.
fn register_watchers(
    connection: &Connection,
    config: &crate::config::Config,
    client_watches_files: bool,
    pending: &mut PendingMap,
) {
    use lsp_types::{FileSystemWatcher, GlobPattern, Registration, RegistrationParams, WatchKind};

    let watchers: Vec<FileSystemWatcher> = watch_globs(config)
        .into_iter()
        .map(|glob| FileSystemWatcher {
            glob_pattern: GlobPattern::String(glob),
            kind: Some(WatchKind::all()),
        })
        .collect();

    // Register file-change watchers (config and pattern files).
    let file_watcher_reg = Registration {
        id: "konform-watch-config".into(),
        method: "workspace/didChangeWatchedFiles".into(),
        register_options: Some(
            serde_json::to_value(lsp_types::DidChangeWatchedFilesRegistrationOptions { watchers })
                .unwrap_or_default(),
        ),
    };

    // Also register for workspace/didChangeConfiguration so that editors
    // notify us when the "konform" settings section changes.
    let settings_change_reg = Registration {
        id: "konform-watch-settings".into(),
        method: "workspace/didChangeConfiguration".into(),
        register_options: None,
    };

    let registrations = if client_watches_files {
        vec![file_watcher_reg, settings_change_reg]
    } else {
        vec![settings_change_reg]
    };
    let params = RegistrationParams { registrations };
    let req_id = lsp_server::RequestId::from("konform-watch-config".to_owned());
    pending.insert(req_id.clone(), PendingKind::RegisterWatchers);
    let req = Request {
        id: req_id,
        method: "client/registerCapability".into(),
        params: serde_json::to_value(params).unwrap_or_default(),
    };
    connection.sender.send(Message::Request(req)).ok();
}

use std::sync::mpsc::Receiver;

use anyhow::ensure;
use helix_core::{Rope, Transaction, diff::compare_ropes, indent::IndentStyle};
use helix_lsp_types::TextEdit;
use zess_platform::{CancellationToken, ProcessSpec};

use super::{
    workspace_edit::{background, poll, text_edit_transaction},
    *,
};
use crate::editor::project_history::PendingTransaction;

const FORMATTER_TIMEOUT: Duration = Duration::from_secs(20);

pub(super) struct Formatting {
    operation: String,
    source: Source,
    step: Step,
}

enum Step {
    Waiting(ServerInstance),
    Preparing(Receiver<Result<Transaction>>),
    External {
        result: Receiver<Result<Transaction>>,
        cancel: CancellationToken,
        deadline: Instant,
    },
}

impl Drop for Step {
    fn drop(&mut self) {
        if let Self::External { cancel, .. } = self {
            cancel.cancel();
        }
    }
}

impl Formatting {
    fn current<'a>(&self, session: &'a Session) -> Result<&'a TextBuffer> {
        let text = self.source.current(session)?;
        ensure!(
            !text.readonly() && session.is_switchable_buffer(self.source.buffer),
            "formatting requires an editable workspace document"
        );
        Ok(text)
    }

    fn prepare(
        &mut self,
        session: &Session,
        result: Result<Value>,
        encoding: Encoding,
    ) -> Result<()> {
        let value = result?;
        let text = self.current(session)?;
        let servers = &session.language_servers;
        ensure!(
            matches!(self.step, Step::Waiting(instance)
                if servers.synchronized_servers(self.source.buffer, self.source.version).any(|id| id == instance)),
            "formatting provider changed"
        );
        let rope = text.rope().clone();
        let path = self.source.path.clone();
        self.step = Step::Preparing(background(move || {
            let edits = serde_json::from_value::<Option<Vec<TextEdit>>>(value)?.unwrap_or_default();
            text_edit_transaction(&rope, &path, edits, encoding)
        })?);
        Ok(())
    }

    fn poll(&self, session: &mut Session) -> Result<Option<CommandOutcome>> {
        self.current(session)?;
        let result = match &self.step {
            Step::Waiting(_) => return Ok(None),
            Step::Preparing(result) | Step::External { result, .. } => result,
        };
        let Some(transaction) = poll(result)? else {
            if let Step::External { deadline, .. } = &self.step
                && Instant::now() >= *deadline
            {
                bail!(
                    "Formatter timed out after {} seconds",
                    FORMATTER_TIMEOUT.as_secs()
                );
            }
            return Ok(None);
        };
        if transaction.changes().is_empty() {
            return Ok(Some(CommandOutcome::Applied));
        }
        let buffer = self.source.buffer;
        let text = session
            .buffers
            .get_mut(&buffer)
            .and_then(Buffer::text)
            .expect("the validated source is an editable text buffer");
        let mut pending = PendingTransaction::new("Format".to_owned());
        pending.commit(buffer, text, transaction);
        session.sync_language_servers();
        Ok(Some(session.finish_project_transaction(pending, Ok(()))))
    }
}

fn run_formatter(
    runner: &dyn ProcessRunner,
    spec: &ProcessSpec,
    rope: &Rope,
    cancel: &CancellationToken,
) -> Result<Transaction> {
    cancel.check()?;
    let input = rope.to_string();
    let output = runner
        .output(spec, Some(input.as_bytes()), cancel)
        .with_context(|| format!("run formatter {}", spec.program.to_string_lossy()))?;
    if !output.status.success() {
        let message = format!(
            "Formatter {} failed ({})",
            spec.program.to_string_lossy(),
            output.status
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        if detail.is_empty() {
            bail!(message);
        }
        return Err(anyhow::anyhow!("{detail}").context(message));
    }
    cancel.check()?;
    let formatted =
        std::str::from_utf8(&output.stdout).context("formatter returned invalid UTF-8")?;
    Ok(compare_ropes(rope, &Rope::from(formatted)))
}

impl Session {
    pub(in crate::editor) fn format_document(
        &mut self,
        buffer: BufferId,
        version: u64,
    ) -> Result<CommandOutcome> {
        let operation = self
            .client_state
            .current_operation
            .clone()
            .context("formatting requires an operation ID")?;
        ensure!(
            !self
                .client_state
                .lsp
                .formatting
                .iter()
                .any(|request| request.source.buffer == buffer),
            "formatting is already in progress for this document"
        );
        self.sync_language_servers();
        let Some(Buffer::Text(text)) = self.buffers.get(&buffer) else {
            bail!("formatting requires an editable file buffer")
        };
        ensure!(
            !text.readonly() && self.is_switchable_buffer(buffer),
            "formatting requires an editable workspace document"
        );
        ensure!(
            version == text.document_version(),
            "document changed before formatting"
        );
        let document = self
            .language_servers
            .documents
            .get(&buffer)
            .context("no formatter for this document")?;
        let source = Source::capture(buffer, text, document)?;
        let step = if let Some(formatter) = &document.formatter {
            let mut spec = ProcessSpec::new(&formatter.command);
            spec.args(&formatter.args)
                .current_dir(source.path.parent().context("missing source directory")?);
            let runner = self.services.borrow().process_runner();
            let rope = text.rope().clone();
            let cancel = CancellationToken::new();
            let token = cancel.clone();
            let result = background(move || run_formatter(runner.as_ref(), &spec, &rope, &token))?;
            Step::External {
                result,
                cancel,
                deadline: Instant::now() + FORMATTER_TIMEOUT,
            }
        } else {
            let (document, server) = self
                .language_servers
                .first_provider(buffer, Feature::Format)
                .context("no synchronized language server supports formatting")?;
            let (style, tab_size) = text.indentation();
            server.request(
                "textDocument/formatting",
                json!({
                    "textDocument": {"uri": document.uri},
                    "options": {"tabSize": tab_size, "insertSpaces": matches!(style, IndentStyle::Spaces(_))}
                }),
                PendingRequest {
                    owner: self.active_client.clone(),
                    target: Request::Format(operation.clone()),
                },
            )?;
            Step::Waiting(server.instance)
        };
        self.client_state
            .pending_operations
            .insert(operation.clone());
        self.client_state.lsp.formatting.push(Formatting {
            operation,
            source,
            step,
        });
        Ok(CommandOutcome::Applied)
    }

    pub(super) fn formatted_document(
        &mut self,
        operation: &str,
        result: Result<Value>,
        encoding: Encoding,
    ) {
        let mut formats = std::mem::take(&mut self.client_state.lsp.formatting);
        if let Some(index) = formats
            .iter()
            .position(|format| format.operation == operation)
            && let Err(error) = formats[index].prepare(self, result, encoding)
        {
            self.finish_formatting(formats.swap_remove(index), Err(error));
        }
        self.client_state.lsp.formatting = formats;
    }

    fn finish_formatting(&mut self, format: Formatting, result: Result<CommandOutcome>) {
        if matches!(format.step, Step::Waiting(_)) {
            self.cancel_language_requests(
                |target| matches!(target, Request::Format(id) if *id == format.operation),
            );
        }
        let outcome = result.unwrap_or_else(|error| CommandOutcome::Failed {
            error: zess_error::ErrorReport::capture(&error),
        });
        self.finish_operation(format.operation, outcome);
    }

    pub(super) fn poll_formatting(&mut self) -> bool {
        let mut formats = std::mem::take(&mut self.client_state.lsp.formatting);
        let mut changed = false;
        for index in (0..formats.len()).rev() {
            if let Some(result) = formats[index].poll(self).transpose() {
                self.finish_formatting(formats.swap_remove(index), result);
                changed = true;
            }
        }
        self.client_state.lsp.formatting = formats;
        changed
    }

    pub(super) fn cancel_formatting(&mut self) {
        for format in std::mem::take(&mut self.client_state.lsp.formatting) {
            self.finish_formatting(format, Err(anyhow::anyhow!("formatting cancelled")));
        }
    }
}

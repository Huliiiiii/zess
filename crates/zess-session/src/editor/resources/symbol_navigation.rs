use zess_plugin::SymbolSourceFingerprint;
use zess_protocol::resource::{
    GitComparison, GitComparisonDocument, GitComparisonOutcome, GitComparisonUnavailable,
};
use zess_services::SymbolValidationTask;

use super::*;

pub(super) struct SymbolValidation {
    generation: u64,
    task: SymbolValidationTask,
    document: GitComparisonDocument,
    version: u64,
}

impl SymbolValidation {
    pub(super) fn temporary_document(&self) -> Option<u64> {
        self.document
            .comparison
            .is_temporary()
            .then_some(self.document.buffer_id)
    }
}

const fn unavailable(error: zess_error::ErrorReport) -> GitComparisonOutcome {
    GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Failed { error })
}

impl Session {
    pub(super) fn validate_symbol_navigation(
        &mut self,
        subscription: u64,
        generation: u64,
        source: SymbolSourceFingerprint,
        outcome: GitComparisonOutcome,
    ) -> Option<GitComparisonOutcome> {
        self.client_state.resources.active.get(&subscription)?;
        let GitComparisonOutcome::Document(document) = outcome else {
            return Some(outcome);
        };
        let Some(text) = self.document(document.buffer_id) else {
            return Some(unavailable(zess_error::ErrorReport::message(
                "The symbol's source document is no longer available",
            )));
        };
        let version = text.document_version();
        let clean_worktree = match &document.comparison {
            GitComparison::Unstaged { .. } if !text.modified() => text.path().map(Path::to_owned),
            _ => None,
        };
        let task =
            self.services
                .borrow_mut()
                .start_symbol_validation(text.text(), source, clean_worktree);
        match task {
            Ok(task) => {
                self.client_state
                    .resources
                    .active
                    .get_mut(&subscription)
                    .unwrap()
                    .source_navigation =
                    Some(SourceNavigation::ValidatingSymbol(SymbolValidation {
                        generation,
                        task,
                        document,
                        version,
                    }));
                None
            }
            Err(error) => {
                if document.comparison.is_temporary() {
                    let _ = self.close_page_document(document.buffer_id, false);
                }
                Some(unavailable(zess_error::ErrorReport::capture(&error)))
            }
        }
    }

    pub(super) fn poll_symbol_validations(&mut self) {
        let mut completed = Vec::new();
        for (&subscription, page) in &mut self.client_state.resources.active {
            let Some(SourceNavigation::ValidatingSymbol(validation)) = &page.source_navigation
            else {
                continue;
            };
            let result = match validation.task.poll() {
                Ok(None) => continue,
                Ok(Some(valid)) => Ok(valid),
                Err(error) => Err(error),
            };
            let Some(SourceNavigation::ValidatingSymbol(SymbolValidation {
                generation,
                document,
                version,
                ..
            })) = page.source_navigation.take()
            else {
                unreachable!("the running validation was polled")
            };
            completed.push((subscription, generation, document, version, result));
        }
        for (subscription, generation, document, version, result) in completed {
            let outcome = match result {
                Ok(true)
                    if self
                        .document(document.buffer_id)
                        .is_some_and(|text| text.document_version() == version) =>
                {
                    self.publish_git_comparison_outcome(
                        subscription,
                        generation,
                        ResourceUpdateKind::GitComparison(GitComparisonOutcome::Symbol {
                            document,
                            version,
                        }),
                    );
                    continue;
                }
                Ok(_) => unavailable(zess_error::ErrorReport::message(
                    "The source has changed since the symbol search",
                )),
                Err(error) => unavailable(zess_error::ErrorReport::capture(&error)),
            };
            if document.comparison.is_temporary() {
                let _ = self.close_page_document(document.buffer_id, false);
            }
            self.publish_git_comparison_outcome(
                subscription,
                generation,
                ResourceUpdateKind::GitComparison(outcome),
            );
        }
    }
}

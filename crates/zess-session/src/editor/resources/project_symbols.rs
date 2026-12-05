use super::*;
use zess_git::{DiffSide, DiffTarget};
use zess_protocol::resource::ProjectSymbol;
use zess_services::{ProjectSymbolSource, SymbolSourceText};

impl Session {
    pub(super) fn start_project_symbols(
        &mut self,
        subscription_id: u64,
        targets: Vec<(DiffSide, DiffTarget)>,
    ) -> Result<()> {
        let sources = targets
            .into_iter()
            .filter_map(|(side, target)| {
                let live = if side == DiffSide::Unstaged
                    && let Some(buffer) =
                        self.workspace_document_at(&self.workspace.join(&target.path))
                {
                    let text = self.document(buffer)?;
                    Some(SymbolSourceText {
                        text: text.text(),
                        language: Some(text.language_id()?.to_owned()),
                    })
                } else {
                    None
                };
                Some(ProjectSymbolSource { side, target, live })
            })
            .collect();
        let filesystem = self.services.borrow().file_system();
        let syntax_provider = self.syntax_provider.clone();
        let task =
            self.services
                .borrow_mut()
                .start_project_symbols(sources, move |path, source| {
                    let mut text = TextBuffer::new_with_path_and_capabilities(
                        &source.text,
                        path,
                        filesystem.clone(),
                        syntax_provider.clone(),
                    );
                    if let Some(language) = source.language {
                        text.set_language(Some(&language))?;
                    }
                    if !text.has_outline() {
                        return Ok(Vec::new());
                    }
                    let symbols = text.outline();
                    if let Some(error) = text.syntax_error() {
                        return Err(error.clone().into());
                    }
                    Ok(symbols)
                })?;
        self.client_state
            .resources
            .project_symbols
            .insert(subscription_id, task);
        Ok(())
    }

    pub(super) fn poll_project_symbols(&mut self) {
        let resources = &mut self.client_state.resources;
        let complete: Vec<_> = resources
            .project_symbols
            .iter()
            .filter_map(|(&id, task)| match task.poll() {
                Ok(None) => None,
                Ok(Some(symbols)) => Some((id, Ok(symbols))),
                Err(error) => Some((id, Err(error))),
            })
            .collect();
        for (id, result) in complete {
            resources.project_symbols.remove(&id);
            let symbols = match result {
                Ok(symbols) => symbols,
                Err(error) => {
                    resources.publish_error(id, 0, &error);
                    continue;
                }
            };
            resources
                .updates
                .push(ResourcePublication::ordered(ResourceUpdate {
                    kind: ResourceUpdateKind::ProjectSymbols(
                        symbols
                            .into_iter()
                            .map(
                                |zess_services::ScannedSymbol {
                                     side,
                                     target,
                                     symbol,
                                     source,
                                 }| {
                                    ProjectSymbol {
                                        side,
                                        target,
                                        symbol,
                                        source,
                                    }
                                },
                            )
                            .collect(),
                    ),
                    document_scoped: false,
                    subscription_id: id,
                    generation: 0,
                    output: PluginOutput::default(),
                    cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                    document: None,
                    patch_revision: None,
                    metadata: None,
                }));
        }
    }
}

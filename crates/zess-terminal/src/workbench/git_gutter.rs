use zess_git::{DiffSide, DiffTarget, IndexSnapshot};
use zess_protocol::resource::{GitComparison, GitComparisonOutcome};
use zess_text::TextBuffer;

use super::{presentation::relative_title, *};
use crate::pages::live_diff::Editor;
use crate::presentation::ChangedLine;

#[derive(Default)]
enum BaselineQuery {
    #[default]
    Idle,
    Reading,
    Invalidated,
}

pub(super) struct Gutter {
    pages: Pages,
    pane: DocumentPane,
    path: String,
    query: BaselineQuery,
    comparison: Option<Editor>,
}

impl Gutter {
    fn read_baseline(&mut self) {
        self.query = BaselineQuery::Reading;
        self.pages.open_git_comparison(
            DiffSide::Unstaged,
            DiffTarget {
                path: self.path.clone(),
                original_path: None,
            },
        );
    }

    fn refresh(&mut self) {
        match self.query {
            BaselineQuery::Idle => self.read_baseline(),
            BaselineQuery::Reading | BaselineQuery::Invalidated => {
                self.query = BaselineQuery::Invalidated;
            }
        }
    }
}

impl Workbench {
    pub(super) fn ensure_git_gutter(&mut self, state: &SessionSnapshot) {
        let target = self
            .active_pane()
            .filter(|pane| self.pages.scope().is_none() && !self.git_comparison_pane(*pane))
            .filter(|_| {
                self.editor
                    .catalog()
                    .is_some_and(|catalog| catalog.implementation("git.sidebar").is_some())
            })
            .and_then(|pane| {
                let buffer = state
                    .buffers
                    .iter()
                    .find(|buffer| buffer.id == pane.buffer_id)?;
                let BufferKind::Text { path: Some(path) } = &buffer.kind else {
                    return None;
                };
                let path = relative_title(path, &state.workspace_root)?;
                Some((pane, path))
            });
        if let Some((pane, path)) = target {
            if let Some(gutter) = &mut self.git_gutter
                && gutter.pane.buffer_id == pane.buffer_id
                && gutter.path == path
            {
                gutter.pane = pane;
                if let Some(editor) = &mut gutter.comparison {
                    editor.pane = pane;
                }
                return;
            }
            if let Some(gutter) = self.git_gutter.take() {
                gutter.pages.discard();
            }
            let mut pages = self.pages.sibling();
            pages.set_source_buffer(None);
            pages.set_focused(false);
            pages.open("git-gutter", json!({}));
            let mut gutter = Gutter {
                pages,
                pane,
                path: path.to_owned(),
                query: BaselineQuery::Idle,
                comparison: None,
            };
            gutter.read_baseline();
            self.git_gutter = Some(gutter);
        } else if let Some(gutter) = self.git_gutter.take() {
            gutter.pages.discard();
        }
    }

    pub(super) fn refresh_git_gutter(&mut self) {
        if let Some(gutter) = &mut self.git_gutter {
            gutter.refresh();
        }
    }

    pub(super) fn reconnect_git_gutter(&mut self) {
        if let Some(gutter) = &mut self.git_gutter {
            gutter.pages.reconnect();
            gutter.read_baseline();
        }
    }

    pub(super) fn git_gutter_subscription(&self, id: u64) -> bool {
        self.git_gutter
            .as_ref()
            .and_then(|gutter| gutter.pages.subscription())
            == Some(id)
    }

    pub(super) fn apply_git_gutter_update(&mut self, update: ResourceUpdate) {
        let gutter = self.git_gutter.as_mut().unwrap();
        let publication = gutter.pages.apply(update);
        if let Some(outcome) = publication.git_comparison {
            match std::mem::take(&mut gutter.query) {
                BaselineQuery::Idle => return,
                BaselineQuery::Reading => {}
                BaselineQuery::Invalidated => {
                    gutter.read_baseline();
                    return;
                }
            }
            match outcome {
                GitComparisonOutcome::Document(document) if document.buffer_id == gutter.pane.buffer_id => {
                    if let GitComparison::Unstaged { baseline, .. } = document.comparison {
                        if let Some(editor) = &mut gutter.comparison {
                            editor.set_baseline(baseline);
                        } else {
                            gutter.comparison = Some(Editor::new(gutter.pane, String::new(), baseline));
                        }
                    }
                }
                GitComparisonOutcome::Unavailable(_) => gutter.comparison = None,
                GitComparisonOutcome::Document(_) | GitComparisonOutcome::Symbol { .. } => {}
            }
        } else if publication.requests.into_iter().any(|request| {
            matches!(request, HostRequest::Action { name, .. } if name == "git.refresh-gutter")
        }) {
            gutter.refresh();
        }
    }

    pub(super) fn update_git_gutter(&mut self, buffer: u64, baseline: &IndexSnapshot) {
        if let Some(editor) = self
            .git_gutter
            .as_mut()
            .and_then(|gutter| gutter.comparison.as_mut())
            && editor.pane.buffer_id == buffer
        {
            editor.set_baseline(baseline.clone());
        }
    }

    pub(super) fn poll_git_gutter(&mut self) -> bool {
        self.git_gutter
            .as_mut()
            .and_then(|gutter| gutter.comparison.as_mut())
            .is_some_and(|editor| editor.poll_comparison(&self.documents))
    }

    pub(super) fn git_gutter_is_ready(&self, pane: DocumentPane) -> bool {
        self.git_gutter
            .as_ref()
            .and_then(|gutter| gutter.comparison.as_ref())
            .is_some_and(|editor| editor.pane.buffer_id == pane.buffer_id)
    }

    pub(super) fn git_gutter_mark(
        &self,
        pane: DocumentPane,
        lines: usize,
        line: usize,
    ) -> Option<ChangedLine> {
        let editor = self.git_gutter.as_ref()?.comparison.as_ref()?;
        if editor.pane.buffer_id != pane.buffer_id {
            return None;
        }
        editor.line_mark(
            self.documents.text(pane.buffer_id).map(TextBuffer::version),
            lines,
            line,
        )
    }

    pub(super) fn git_gutter_command(&mut self, name: &str, pane: DocumentPane) -> Result<bool> {
        let Some(editor) = self
            .git_gutter
            .as_mut()
            .and_then(|gutter| gutter.comparison.as_mut())
            .filter(|editor| editor.pane.buffer_id == pane.buffer_id)
        else {
            return Ok(false);
        };
        editor.pane = pane;
        match name {
            "diff.apply-selection" => editor.stage(&mut self.documents)?,
            name if let Some(motion) = zess_plugin::HunkMotion::parse(name) => {
                editor.move_hunk(motion, &mut self.documents)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

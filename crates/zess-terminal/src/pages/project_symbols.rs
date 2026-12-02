use zess_filter::{Case, Filter, Query, QueryKind};
use zess_git::{DiffSide, DiffTarget};
use zess_protocol::resource::ProjectSymbol;
use zess_ui::DisplayRow;

use super::*;

#[derive(Clone)]
pub(super) struct ProjectSymbols {
    side: DiffSide,
    targets: Vec<DiffTarget>,
    symbols: Vec<ProjectSymbol>,
    filter: Filter,
}

impl ProjectSymbols {
    pub(super) fn request(&self, subscription_id: u64) -> ResourceRequest {
        ResourceRequest::ProjectSymbols {
            subscription_id,
            side: self.side,
            targets: self.targets.clone(),
        }
    }

    fn rows(&self) -> Vec<DisplayRow> {
        self.symbols
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let text = format!(
                    "{}:{}  {} {}",
                    entry.target.path.escape_debug(),
                    entry.symbol.line + 1,
                    entry.symbol.kind,
                    entry.symbol.name,
                );
                self.filter.is_match(&text).then(|| DisplayRow {
                    id: index.to_string(),
                    text,
                    depth: entry.symbol.depth,
                    ..DisplayRow::default()
                })
            })
            .collect()
    }
}

impl Pages {
    pub(crate) fn open_project_symbols(&mut self, side: DiffSide, targets: Vec<DiffTarget>) {
        self.resume();
        self.release(false);
        let mut page = Page::new(
            self.transport.allocate_page(),
            PageSource {
                kind: "git-project-symbols".into(),
                argument: Value::Null,
            },
            None,
        );
        page.display.title = match side {
            DiffSide::Staged => "Staged symbols",
            DiffSide::Unstaged => "Unstaged symbols",
        }
        .into();
        page.options = json!({"double-click-command": "git.project-diff.symbols.open"});
        page.project_symbols = Some(ProjectSymbols {
            side,
            targets,
            symbols: Vec::new(),
            filter: Filter::default(),
        });
        self.stack.push(page);
        self.subscribe();
    }

    pub(crate) fn selected_project_symbol(&self) -> Option<(DiffSide, &ProjectSymbol)> {
        let page = self.stack.last()?;
        let symbols = page.project_symbols.as_ref()?;
        let index = self.primary_item()?.parse::<usize>().ok()?;
        Some((symbols.side, symbols.symbols.get(index)?))
    }

    pub(super) fn receive_project_symbols(&mut self, symbols: Vec<ProjectSymbol>) {
        let page = self.stack.last_mut().unwrap();
        let Some(project) = &mut page.project_symbols else {
            return;
        };
        page.display.loading = false;
        project.symbols = symbols;
        let rows = project.rows();
        self.publish_local_items(rows, None);
    }

    pub(super) fn filter_project_symbols(&mut self, filter: Option<PageFilter>) {
        let compiled = filter.as_ref().map(|filter| {
            let kind = match filter.kind {
                FilterKind::Plain => QueryKind::Plain,
                FilterKind::Glob => QueryKind::Glob,
                FilterKind::Regex => QueryKind::Regex,
            };
            Filter::compile(
                &Query {
                    kind,
                    text: filter.text.clone(),
                },
                Case::Insensitive,
            )
        });
        let compiled = match compiled.transpose() {
            Ok(compiled) => compiled.unwrap_or_default(),
            Err(error) => {
                self.effects.push(HostRequest::Message {
                    text: error.to_string(),
                });
                return;
            }
        };
        let page = self.stack.last_mut().unwrap();
        page.position.filter = filter;
        let project = page.project_symbols.as_mut().unwrap();
        project.filter = compiled;
        let rows = project.rows();
        self.publish_local_items(rows, None);
    }
}

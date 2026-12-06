use zess_filter::Filter;
use zess_git::{DiffSide, DiffTarget};
use zess_protocol::resource::ProjectSymbol;
use zess_ui::DisplayRow;

use super::*;

#[derive(Clone)]
pub(super) struct ProjectSymbols {
    targets: Vec<(DiffSide, DiffTarget)>,
    symbols: Vec<(String, ProjectSymbol)>,
    filter: Filter,
}

fn symbol_id(entry: &ProjectSymbol) -> String {
    let side = entry.side.as_str();
    let path = &entry.target.path;
    format!("{side}:{}:{path}:{}", path.len(), entry.symbol.id)
}

impl ProjectSymbols {
    pub(super) fn request(&self, subscription_id: u64) -> ResourceRequest {
        ResourceRequest::ProjectSymbols {
            subscription_id,
            targets: self.targets.clone(),
        }
    }

    pub(super) const fn filter(&self) -> &Filter {
        &self.filter
    }

    pub(super) fn set_filter(&mut self, filter: Filter) {
        self.filter = filter;
    }

    fn rows(&self) -> Vec<DisplayRow> {
        self.symbols
            .iter()
            .filter_map(|(id, entry)| {
                let text = format!(
                    "{}:{}  {} {}",
                    entry.target.path.escape_debug(),
                    entry.symbol.line + 1,
                    entry.symbol.kind,
                    entry.symbol.name,
                );
                self.filter.is_match(&text).then(|| DisplayRow {
                    id: id.clone(),
                    matches: self.filter.match_ranges(&text),
                    text,
                    depth: entry.symbol.depth,
                    ..DisplayRow::default()
                })
            })
            .collect()
    }
}

impl Pages {
    pub(crate) fn open_project_symbols(&mut self, targets: Vec<(DiffSide, DiffTarget)>) {
        self.resume();
        self.release(false);
        let mut page = Page::new(
            self.transport.allocate_page(),
            PageSource {
                kind: "git-project-symbols".into(),
                argument: Value::Null,
            },
            None,
            self.identities().clone(),
        );
        page.display.title = "Project Diff symbols".into();
        page.options = json!({"double-click-command": "git.project-diff.symbols.open"});
        page.rows = PageRows::ProjectSymbols(ProjectSymbols {
            targets,
            symbols: Vec::new(),
            filter: Filter::default(),
        });
        self.stack.push(page);
        self.subscribe();
    }

    pub(crate) fn selected_project_symbol(&self) -> Option<&ProjectSymbol> {
        let page = self.stack.last()?;
        let PageRows::ProjectSymbols(symbols) = &page.rows else {
            return None;
        };
        let primary = self.primary_item()?;
        symbols
            .symbols
            .iter()
            .find_map(|(id, entry)| (id == primary).then_some(entry))
    }

    pub(super) fn receive_project_symbols(&mut self, symbols: Vec<ProjectSymbol>) {
        let page = self.stack.last_mut().unwrap();
        let PageRows::ProjectSymbols(project) = &mut page.rows else {
            return;
        };
        page.display.loading = false;
        project.symbols = symbols
            .into_iter()
            .map(|entry| (symbol_id(&entry), entry))
            .collect();
        self.publish_project_symbol_rows();
    }

    pub(super) fn publish_project_symbol_rows(&mut self) {
        let project = self
            .stack
            .last()
            .and_then(|page| match &page.rows {
                PageRows::ProjectSymbols(symbols) => Some(symbols),
                _ => None,
            })
            .expect("publishing Project Diff symbols requires its list");
        let rows = project.rows();
        self.publish_local_items(rows, None);
    }
}

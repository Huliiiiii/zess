use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    rc::Rc,
};

use zess_filter::Case;
use zess_git::GitStatusRevision;
use zess_plugin::{
    BindingCatalog, BindingCommand, FileBadges, FileEdit, FileTree, FileTreeDirectory, FileTreeKey,
    FileTreeListing, HostRequest, ItemNavigation, ItemSelection, ModeId, PageDataSource,
    PathFilter, WorkspaceFileTree, file_tree_parent, set_file_tree_expanded, workspace_file_row,
    write_workspace_file_row,
};
use zess_protocol::resource::{
    CachedDirectory, PageCacheEntry, PageCacheKey, PageId, ResourceEvent, ResourceUpdate,
};
use zess_protocol::{CommandAction, CommandTarget};
use zess_ui::{Display, DisplayRow};

use super::{
    ItemGesture, Page, PageRows, Pages, PendingFileEdit,
    cache::{self, Cache},
    filter::filter_query,
};

#[derive(Default)]
pub(super) struct DirectoryCache(Cache<PageCacheEntry, Rc<FileTreeDirectory>>);

impl DirectoryCache {
    pub(super) fn entries(&self) -> impl Iterator<Item = &PageCacheEntry> {
        self.0.iter().map(|(entry, _)| entry)
    }

    pub(super) fn invalidate(&mut self, entries: &[PageCacheEntry]) {
        self.0.retain(|entry| !entries.contains(entry));
    }

    pub(super) fn forget_page(&mut self, page_id: PageId) {
        self.0.retain(|entry| entry.page_id != page_id);
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    fn directory(
        &mut self,
        page_id: PageId,
        key: FileTreeKey,
    ) -> Option<(PageCacheEntry, Rc<FileTreeDirectory>)> {
        let key = PageCacheKey::FileTreeDirectory(key);
        let entry = self.0.iter().find_map(|(entry, _)| {
            (entry.page_id == page_id && entry.key == key).then(|| entry.clone())
        })?;
        let data = self.0.get(&entry).cloned()?;
        Some((entry, data))
    }

    fn store(&mut self, entry: PageCacheEntry, data: FileTreeDirectory) -> Rc<FileTreeDirectory> {
        self.0
            .retain(|existing| existing.page_id != entry.page_id || existing.key != entry.key);
        let data = Rc::new(data);
        if let Some(bytes) =
            cache::payload_size(|writer| serde_json::to_writer(writer, data.as_ref()))
        {
            self.0.insert(entry, Rc::clone(&data), bytes);
        }
        data
    }

    fn reconstruct(
        &mut self,
        page_id: PageId,
        tree: &mut FileTree,
        transfers: Vec<CachedDirectory>,
    ) -> Option<Vec<DisplayRow>> {
        let directories = transfers
            .iter()
            .map(|transfer| {
                let PageCacheKey::FileTreeDirectory(key) = &transfer.entry.key else {
                    return None;
                };
                (transfer.entry.page_id == page_id && key.show_ignored == tree.show_ignored)
                    .then_some((key.path.as_str(), transfer))
            })
            .collect::<Option<BTreeMap<_, _>>>()?;
        // Resolve all references before admitting these payloads, which can evict previous entries.
        let mut closed = Vec::new();
        let reconstructed = tree.rows("", |path| {
            let transfer = directories.get(path)?;
            let directory = transfer
                .data
                .as_ref()
                .or_else(|| self.0.get(&transfer.entry).map(Rc::as_ref))?;
            closed.extend(
                directory
                    .rows
                    .iter()
                    .filter(|row| row.directory && !tree.expanded.contains(&row.row.id))
                    .map(|row| (row.row.id.clone(), FileTreeListing::Closed)),
            );
            Some(directory.clone())
        });
        tree.directories.extend(closed);
        for transfer in transfers {
            if let Some(data) = transfer.data {
                self.store(transfer.entry, data);
            }
        }
        reconstructed
    }
}

pub(super) struct FileNavigation {
    path: String,
    expanded: bool,
}

pub(super) struct PendingFileRows {
    navigation: Option<FileNavigation>,
    published_selection: ItemSelection,
    selection_change: Option<ItemNavigation>,
}

#[derive(Default)]
pub(super) enum FileRows {
    #[default]
    Untracked,
    Verifying(PendingFileRows),
    Confirmed {
        tree: FileTree,
        entries: Vec<PageCacheEntry>,
    },
    WorkspaceFind(Box<LocalFiles>),
}

pub(super) enum FileRowsUpdate {
    None,
    Missing,
    Selection(ItemNavigation),
    Directories(Vec<String>),
}

enum FileAction<'a> {
    Filter(&'a PathFilter),
    Left,
    Right,
    Toggle,
}

enum FileMessage<'a> {
    Received {
        source: WorkspaceFileTree,
        directories: Vec<CachedDirectory>,
        display: &'a mut Display,
        selection: &'a mut Option<ItemSelection>,
    },
    Local {
        action: FileAction<'a>,
        height: u16,
    },
}

#[derive(Default)]
struct FileRequests {
    directories: Option<Vec<String>>,
    selection: Option<ItemNavigation>,
}

#[derive(Default)]
pub(super) struct LocalFiles {
    expanded: BTreeSet<String>,
    source: WorkspaceFileTree,
    directories: BTreeMap<String, (Option<PageCacheEntry>, Rc<FileTreeDirectory>)>,
    stale: BTreeSet<String>,
    filter: PathFilter,
    requested: BTreeSet<String>,
}

#[derive(Default)]
struct LocalProjection {
    rows: Vec<DisplayRow>,
    open: BTreeSet<String>,
    missing: BTreeSet<String>,
    loading: bool,
}

impl LocalFiles {
    fn receive(
        &mut self,
        mut source: WorkspaceFileTree,
        page_id: PageId,
        directories: Vec<CachedDirectory>,
        cache: &mut DirectoryCache,
    ) {
        if source.show_ignored != self.source.show_ignored {
            self.directories.clear();
            self.stale.clear();
            self.requested.clear();
        }
        for (path, entries) in std::mem::take(&mut source.entries) {
            self.stale.remove(&path);
            self.directories.insert(
                path,
                (
                    None,
                    Rc::new(FileTreeDirectory {
                        entries: Some(entries),
                        ..Default::default()
                    }),
                ),
            );
        }
        for transfer in directories {
            let PageCacheKey::FileTreeDirectory(key) = &transfer.entry.key else {
                continue;
            };
            if transfer.entry.page_id != page_id || key.show_ignored != source.show_ignored {
                continue;
            }
            let path = key.path.clone();
            let data = if let Some(data) = transfer.data {
                cache.store(transfer.entry.clone(), data)
            } else if let Some((entry, data)) = self.directories.get(&path)
                && entry.as_ref() == Some(&transfer.entry)
            {
                Rc::clone(data)
            } else if let Some(data) = cache.0.get(&transfer.entry) {
                Rc::clone(data)
            } else {
                continue;
            };
            self.stale.remove(&path);
            self.directories.insert(path, (Some(transfer.entry), data));
        }
        self.stale
            .retain(|path| source.directories.get(path) != Some(&FileTreeListing::Failed));
        if source.badges.is_some()
            && self
                .source
                .git_scan
                .is_some_and(|scan| source.git_scan.is_none_or(|incoming| incoming < scan))
        {
            source.badges = self.source.badges.take();
            source.git_scan = self.source.git_scan;
        }
        self.source = source;
    }

    fn change_expansion(&mut self, path: &str, action: &FileAction<'_>) -> bool {
        let directory = self
            .directories
            .get(file_tree_parent(path))
            .and_then(|(_, data)| data.entries.as_ref())
            .is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| entry.path == path && entry.directory)
            });
        if !directory || self.filter.contains_scope(path) {
            return false;
        }
        match (action, self.expanded.contains(path)) {
            (FileAction::Left | FileAction::Toggle, true) => {
                self.expanded.remove(path);
                let prefix = format!("{path}/");
                self.expanded.retain(|child| !child.starts_with(&prefix));
            }
            (FileAction::Right | FileAction::Toggle, false) => {
                self.expanded.insert(path.into());
            }
            _ => return false,
        }
        true
    }

    fn visit(
        &mut self,
        path: &str,
        depth: usize,
        page_id: PageId,
        cache: &mut DirectoryCache,
        projection: &mut LocalProjection,
    ) {
        projection.open.insert(path.into());
        let listing = self.source.directories.get(path);
        if listing == Some(&FileTreeListing::Failed) {
            return;
        }
        let data = self
            .directories
            .get(path)
            .map(|(_, data)| Rc::clone(data))
            .or_else(|| {
                let (key, data) = cache.directory(
                    page_id,
                    FileTreeKey {
                        path: path.into(),
                        show_ignored: self.source.show_ignored,
                    },
                )?;
                self.directories
                    .insert(path.into(), (Some(key), Rc::clone(&data)));
                Some(data)
            });
        let Some(directory) = data.filter(|_| !self.stale.contains(path)) else {
            projection.loading = true;
            if listing != Some(&FileTreeListing::Loading) {
                projection.missing.insert(path.into());
            }
            return;
        };
        let Some(entries) = &directory.entries else {
            return;
        };
        for entry in entries {
            let reveals_scope = entry.directory && self.filter.contains_scope(&entry.path);
            let expanded =
                entry.directory && (reveals_scope || self.expanded.contains(&entry.path));
            if reveals_scope || self.filter.is_match(&entry.path) {
                let edit = self
                    .source
                    .pending
                    .iter()
                    .find_map(|(path, edit)| (path == &entry.path).then_some(edit));
                projection.rows.push(workspace_file_row(
                    entry,
                    depth,
                    expanded,
                    &self.filter,
                    edit,
                    self.source
                        .badges
                        .as_ref()
                        .and_then(|badges| badges.get(&entry.path, entry.directory)),
                ));
            }
            if expanded && (reveals_scope || self.filter.is_in_scope(&entry.path)) {
                self.visit(&entry.path, depth + 1, page_id, cache, projection);
            }
        }
    }

    fn publish(
        &mut self,
        page_id: PageId,
        cache: &mut DirectoryCache,
        display: &mut Display,
        header: String,
    ) -> Option<Vec<String>> {
        let mut projection = LocalProjection::default();
        self.visit("", 0, page_id, cache, &mut projection);
        self.directories
            .retain(|path, _| projection.open.contains(path));
        for (path, edit) in &self.source.pending {
            if let FileEdit::Create { directory } = edit
                && self.filter.is_match(path)
            {
                let mut row = DisplayRow {
                    id: path.clone(),
                    ..DisplayRow::default()
                };
                write_workspace_file_row(
                    &mut row,
                    path,
                    *directory,
                    false,
                    &self.filter.match_ranges(path),
                    Some(edit),
                );
                projection.rows.push(row);
            }
        }
        display.rows = projection.rows;
        display.loading = projection.loading;
        display.header = header;
        display.rows_revision = None;

        if projection.missing.is_empty() {
            self.requested.clear();
            None
        } else if self.requested != projection.missing {
            self.requested = projection.missing;
            Some(projection.open.into_iter().collect())
        } else {
            None
        }
    }

    fn selection_stale(&self, selection: &ItemSelection) -> bool {
        let is_stale = |path: &str| {
            let mut parent = file_tree_parent(path);
            loop {
                if self.stale.contains(parent) {
                    return true;
                }
                if parent.is_empty() {
                    return false;
                }
                parent = file_tree_parent(parent);
            }
        };
        selection.primary.as_deref().is_some_and(is_stale)
            || selection.selected.iter().any(|path| is_stale(path))
    }
}

impl Page {
    pub(super) fn verifying_file_rows(&self) -> bool {
        match &self.rows {
            PageRows::Plugin(FileRows::Verifying(_)) => true,
            PageRows::WorkspaceFiles(files) => files.selection_stale(&self.position.selection),
            _ => false,
        }
    }

    pub(super) const fn has_local_file_rows(&self) -> bool {
        matches!(self.rows, PageRows::WorkspaceFiles(_))
    }

    pub(super) fn local_file_filter(&self) -> Option<&PathFilter> {
        match &self.rows {
            PageRows::WorkspaceFiles(files) => Some(&files.filter),
            _ => None,
        }
    }

    pub(super) fn files_expansion(&self) -> Option<BTreeSet<String>> {
        if let PageRows::WorkspaceFiles(files) | PageRows::Plugin(FileRows::WorkspaceFind(files)) =
            &self.rows
        {
            Some(files.expanded.clone())
        } else {
            self.position.files_expanded.clone()
        }
    }

    fn begin_file_validation(&mut self) -> &mut PendingFileRows {
        if !matches!(self.rows, PageRows::Plugin(FileRows::Verifying(_))) {
            self.rows = PageRows::Plugin(FileRows::Verifying(PendingFileRows {
                navigation: None,
                published_selection: self.position.selection.clone(),
                selection_change: None,
            }));
            self.display.loading = true;
            self.jump = None;
            self.gesture = ItemGesture::Idle;
        }
        let PageRows::Plugin(FileRows::Verifying(pending)) = &mut self.rows else {
            unreachable!()
        };
        pending
    }

    pub(super) fn revalidate_file_rows(&mut self) {
        if let PageRows::WorkspaceFiles(files) | PageRows::Plugin(FileRows::WorkspaceFind(files)) =
            &mut self.rows
        {
            files.stale.extend(files.directories.keys().cloned());
            files.directories.clear();
            files.requested.clear();
            self.display.loading = true;
            return;
        }
        if self.data_source == PageDataSource::DirectoryTree
            && (!matches!(self.rows, PageRows::Plugin(FileRows::Untracked))
                || !self.display.rows.is_empty())
        {
            self.begin_file_validation().navigation = None;
        }
    }

    pub(super) const fn verified_file_selection(&self) -> &ItemSelection {
        match &self.rows {
            PageRows::Plugin(FileRows::Verifying(pending)) => &pending.published_selection,
            _ => &self.position.selection,
        }
    }

    pub(super) const fn defer_file_selection(&mut self, navigation: ItemNavigation) -> bool {
        let PageRows::Plugin(FileRows::Verifying(pending)) = &mut self.rows else {
            return false;
        };
        pending.selection_change = Some(navigation);
        true
    }

    pub(super) const fn has_deferred_file_selection(&self) -> bool {
        matches!(&self.rows, PageRows::Plugin(FileRows::Verifying(pending)) if pending.selection_change.is_some())
    }

    pub(super) fn file_cache_invalidated(&mut self, entries: &[PageCacheEntry]) {
        if let PageRows::WorkspaceFiles(files) | PageRows::Plugin(FileRows::WorkspaceFind(files)) =
            &mut self.rows
        {
            files.directories.retain(|path, (entry, _)| {
                if entry.as_ref().is_some_and(|entry| entries.contains(entry)) {
                    files.stale.insert(path.clone());
                    files.requested.remove(path);
                    false
                } else {
                    true
                }
            });
            return;
        }
        let PageRows::Plugin(FileRows::Confirmed {
            entries: active, ..
        }) = &self.rows
        else {
            return;
        };
        if entries.iter().any(|entry| active.contains(entry)) {
            self.revalidate_file_rows();
        }
    }

    pub(super) fn receive_file_rows(
        &mut self,
        update: &mut ResourceUpdate,
        cache: &mut DirectoryCache,
    ) -> FileRowsUpdate {
        if self.data_source == PageDataSource::WorkspaceFiles {
            if let Some(source) = update.output.workspace_files.take() {
                let requests = self.update_workspace_files(
                    FileMessage::Received {
                        source,
                        directories: std::mem::take(&mut update.cache.directories),
                        display: update
                            .output
                            .display
                            .as_mut()
                            .expect("a Files projection includes its display"),
                        selection: &mut update.output.selection,
                    },
                    cache,
                );
                return if let Some(paths) = requests.directories {
                    FileRowsUpdate::Directories(paths)
                } else if let Some(navigation) = requests.selection {
                    FileRowsUpdate::Selection(navigation)
                } else {
                    FileRowsUpdate::None
                };
            }
            if update.output.display.is_some() && self.has_local_file_rows() {
                let PageRows::WorkspaceFiles(files) = std::mem::take(&mut self.rows) else {
                    unreachable!();
                };
                self.rows = PageRows::Plugin(FileRows::WorkspaceFind(files));
            }
            return FileRowsUpdate::None;
        }
        if self.data_source != PageDataSource::DirectoryTree {
            return FileRowsUpdate::None;
        }
        let Some(display) = update.output.display.as_mut() else {
            return FileRowsUpdate::None;
        };
        let Some(mut tree) = update.output.file_tree.take() else {
            if self.verifying_file_rows() && display.loading && !self.display.rows.is_empty() {
                display.rows.clear();
                update.output.selection = None;
                return FileRowsUpdate::None;
            }
            return self.confirm_file_rows(update, FileRows::Untracked);
        };
        if tree.is_loading() {
            self.begin_file_validation();
            if !self.display.rows.is_empty() {
                display.loading = true;
                display.rows.clear();
                update.output.selection = None;
            }
            return FileRowsUpdate::None;
        }
        let entries = if update.cache.directories.is_empty() {
            Vec::new()
        } else {
            let transfers = std::mem::take(&mut update.cache.directories);
            let entries = transfers
                .iter()
                .map(|transfer| transfer.entry.clone())
                .collect();
            let Some(rows) = cache.reconstruct(self.position.page_id, &mut tree, transfers) else {
                self.begin_file_validation();
                display.loading = true;
                display.rows.clear();
                update.output.selection = None;
                return FileRowsUpdate::Missing;
            };
            display.rows = rows;
            entries
        };
        if let PageRows::Plugin(FileRows::Verifying(PendingFileRows {
            navigation: Some(navigation),
            ..
        })) = &self.rows
            && tree.directories.contains_key(&navigation.path)
            && tree.expanded.contains(&navigation.path) != navigation.expanded
        {
            display.loading = true;
            display.rows.clear();
            update.output.selection = None;
            return FileRowsUpdate::None;
        }
        self.confirm_file_rows(update, FileRows::Confirmed { tree, entries })
    }

    fn workspace_files(&mut self, source: &WorkspaceFileTree) -> &mut LocalFiles {
        if !self.has_local_file_rows()
            && let PageRows::Plugin(FileRows::WorkspaceFind(files)) = std::mem::take(&mut self.rows)
        {
            self.rows = PageRows::WorkspaceFiles(files);
        }
        if !self.has_local_file_rows() {
            let filter = self
                .position
                .filter
                .as_ref()
                .and_then(|filter| PathFilter::compile(&filter_query(filter), Case::Sensitive).ok())
                .unwrap_or_default();
            self.rows = PageRows::WorkspaceFiles(Box::new(LocalFiles {
                expanded: self
                    .position
                    .files_expanded
                    .take()
                    .unwrap_or_else(|| source.expanded.clone()),
                filter,
                ..Default::default()
            }));
        }
        let PageRows::WorkspaceFiles(files) = &mut self.rows else {
            unreachable!();
        };
        files
    }

    fn update_workspace_files(
        &mut self,
        message: FileMessage<'_>,
        cache: &mut DirectoryCache,
    ) -> FileRequests {
        let page_id = self.position.page_id;
        match message {
            FileMessage::Received {
                source,
                directories,
                display,
                selection,
            } => {
                let header = self.file_filter_header();
                let files = self.workspace_files(&source);
                files.receive(source, page_id, directories, cache);
                let directories = files.publish(page_id, cache, display, header);
                let selection = if display.loading && display.rows.is_empty() {
                    None
                } else {
                    let selection =
                        selection.get_or_insert_with(|| self.position.selection.clone());
                    let previous = selection.primary.clone();
                    selection.reconcile(&display.rows);
                    (selection.primary != previous
                        && selection.primary.is_some()
                        && self.filter_edit.is_none())
                    .then_some(ItemNavigation::Jump)
                };
                FileRequests {
                    directories,
                    selection,
                }
            }
            FileMessage::Local { action, height } => {
                let PageRows::WorkspaceFiles(files) = &mut self.rows else {
                    unreachable!()
                };
                let previous = if let FileAction::Filter(filter) = action {
                    files.filter.clone_from(filter);
                    None
                } else {
                    let Some(path) = self.position.selection.primary.as_deref() else {
                        return FileRequests::default();
                    };
                    if !files.change_expansion(path, &action) {
                        let parent = file_tree_parent(path);
                        if !matches!(action, FileAction::Left)
                            || parent.is_empty()
                            || !self.display.rows.iter().any(|row| row.id == parent)
                        {
                            return FileRequests::default();
                        }
                        self.position.selection = ItemSelection {
                            primary: Some(parent.into()),
                            selected: vec![parent.into()],
                            anchor: Some(parent.into()),
                        };
                        return FileRequests {
                            directories: None,
                            selection: Some(ItemNavigation::Jump),
                        };
                    }
                    Some(path.to_owned())
                };

                let anchors = self.item_anchors();
                let header = self.file_filter_header();
                let PageRows::WorkspaceFiles(files) = &mut self.rows else {
                    unreachable!()
                };
                let directories = files.publish(page_id, cache, &mut self.display, header);
                self.visible_rows = None;
                self.measure_display();
                self.restore_item_anchors(anchors, height);
                self.jump = None;
                let selection = previous
                    .is_some_and(|id| Some(&id) != self.position.selection.primary.as_ref())
                    .then_some(ItemNavigation::Jump);
                FileRequests {
                    directories,
                    selection,
                }
            }
        }
    }

    pub(super) fn file_filter_header(&self) -> String {
        self.position
            .filter
            .as_ref()
            .filter(|_| self.position.mode != ModeId::FILTER)
            .map_or_else(String::new, |filter| format!("/{}", filter.text))
    }

    fn confirm_file_rows(
        &mut self,
        update: &mut ResourceUpdate,
        state: FileRows,
    ) -> FileRowsUpdate {
        let previous = std::mem::replace(&mut self.rows, PageRows::Plugin(state));
        let PageRows::Plugin(FileRows::Verifying(PendingFileRows {
            selection_change: Some(navigation),
            ..
        })) = previous
        else {
            return FileRowsUpdate::None;
        };
        let mut selection = self.position.selection.clone();
        selection.reconcile(&update.output.display.as_ref().unwrap().rows);
        update.output.selection = Some(selection);
        FileRowsUpdate::Selection(navigation)
    }

    pub(super) fn navigate_file_rows(&mut self, event: &str, cache: &mut DirectoryCache) -> bool {
        let PageRows::Plugin(FileRows::Confirmed { tree, .. }) = &self.rows else {
            return false;
        };
        if self.position.mode != ModeId::NORMAL || self.position.filter.is_some() {
            return false;
        }
        let Some(path) = self.position.selection.primary.as_deref() else {
            return false;
        };
        if !tree.directories.contains_key(path) {
            return false;
        }
        let open = match (event, tree.expanded.contains(path)) {
            ("left" | "toggle", true) => false,
            ("right" | "toggle", false) => true,
            _ => return false,
        };
        let Some(index) = self.display.rows.iter().position(|row| row.id == path) else {
            return false;
        };
        let navigation = FileNavigation {
            path: path.into(),
            expanded: open,
        };
        let children = if open {
            tree.rows(path, |path| {
                cache
                    .directory(
                        self.position.page_id,
                        FileTreeKey {
                            path: path.into(),
                            show_ignored: tree.show_ignored,
                        },
                    )
                    .map(|(_, data)| data.as_ref().clone())
            })
        } else {
            Some(Vec::new())
        };
        if let Some(children) = children {
            let row = &mut self.display.rows[index];
            set_file_tree_expanded(row, open);
            let depth = row.depth;
            let start = index + 1;
            let end = start
                + self.display.rows[start..]
                    .iter()
                    .take_while(|row| row.depth > depth)
                    .count();
            self.display.rows.splice(start..end, children);
            self.display.rows_revision = None;
            self.visible_rows = None;
            self.measure_display();
        }
        self.begin_file_validation().navigation = Some(navigation);
        true
    }
}

impl Pages {
    pub(crate) fn track_file_edit(
        &self,
        action: &CommandAction,
        catalog: Option<&BindingCatalog>,
    ) -> Option<PendingFileEdit> {
        let page = self.stack.last()?;
        if page.position.source.kind.as_str() != "files" {
            return None;
        }
        let subscription = match action {
            CommandAction::PagePrompt {
                subscription_id,
                purpose,
                text,
                cancelled: false,
                ..
            } if !text.is_empty() && matches!(purpose.as_str(), "create" | "rename") => {
                *subscription_id
            }
            CommandAction::Invoke {
                target:
                    CommandTarget::Page {
                        subscription_id, ..
                    },
                name,
                ..
            } if matches!(catalog?.implementation(name), Some(BindingCommand::BufferEvent { kind, event }) if kind == "files" && event == "delete") => {
                *subscription_id
            }
            CommandAction::Request {
                target:
                    CommandTarget::Page {
                        subscription_id, ..
                    },
                request: HostRequest::BufferEvent { kind, event, .. },
            } if kind == "files" && event == "delete" => *subscription_id,
            _ => return None,
        };
        if page.subscription_id() != Some(subscription) {
            return None;
        }
        let model = page.position.model_id();
        self.transport.pending_file_edits.borrow_mut().push(model);
        Some(PendingFileEdit {
            model,
            transport: self.transport.clone(),
        })
    }

    pub(super) fn apply_workspace_file_badges(
        &mut self,
        scan: GitStatusRevision,
        badges: &FileBadges,
    ) {
        for page in self
            .stack
            .iter_mut()
            .chain(&mut self.cached)
            .chain(self.inactive_tabs.values_mut().flatten())
        {
            let active = page.has_local_file_rows();
            let (PageRows::WorkspaceFiles(files)
            | PageRows::Plugin(FileRows::WorkspaceFind(files))) = &mut page.rows
            else {
                continue;
            };
            let Some(previous) = &mut files.source.badges else {
                continue;
            };
            if files.source.git_scan.is_some_and(|current| current >= scan) {
                continue;
            }
            files.source.git_scan = Some(scan);
            if previous == badges {
                continue;
            }
            previous.clone_from(badges);
            if !active {
                continue;
            }
            let directories = files
                .directories
                .values()
                .filter_map(|(_, data)| data.entries.as_deref())
                .flatten()
                .filter(|entry| entry.directory)
                .map(|entry| entry.path.as_str())
                .collect::<HashSet<_>>();
            let pending = files
                .source
                .pending
                .iter()
                .map(|(path, _)| path.as_str())
                .collect::<HashSet<_>>();
            for row in &mut page.display.rows {
                if pending.contains(row.id.as_str()) {
                    continue;
                }
                let directory = directories.contains(row.id.as_str());
                row.style = if directory {
                    "directory".into()
                } else {
                    String::new()
                };
                row.cells.clear();
                if let Some(badge) = badges.get(&row.id, directory) {
                    badge.decorate(row);
                }
            }
            page.measure_display();
        }
    }

    pub(super) fn apply_local_file_filter(&mut self, filter: &PathFilter) -> bool {
        self.apply_file_action(FileAction::Filter(filter))
    }

    pub(super) fn navigate_local_file_rows(&mut self, event: &str) -> bool {
        let action = match event {
            "left" => FileAction::Left,
            "right" => FileAction::Right,
            "toggle" => FileAction::Toggle,
            _ => return false,
        };
        self.apply_file_action(action)
    }

    fn apply_file_action(&mut self, action: FileAction<'_>) -> bool {
        let Some(page) = self
            .stack
            .last_mut()
            .filter(|page| page.has_local_file_rows())
        else {
            return false;
        };
        let requests = page.update_workspace_files(
            FileMessage::Local {
                action,
                height: self.height,
            },
            &mut self.transport.file_cache.borrow_mut(),
        );
        if let Some(paths) = requests.directories {
            self.update(ResourceEvent::FileDirectories { paths });
        }
        if let Some(navigation) = requests.selection {
            self.update(ResourceEvent::Select { navigation });
        }
        true
    }
}

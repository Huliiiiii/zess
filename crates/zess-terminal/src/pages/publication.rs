use super::{render_cache::RowsProjection, subscription::PageReply, *};

#[derive(Default)]
struct ListPublication {
    show_preview: bool,
    settled_empty_file_rows: bool,
    next_event: Option<ResourceEvent>,
}

impl Page {
    fn apply_list_metadata(&mut self, update: &ResourceUpdate, transport: &PageTransport) -> bool {
        let Some(metadata) = &update.metadata else {
            return false;
        };
        self.item_filter_domain = metadata.item_filter_domain;
        let policy_changed = metadata.cache_policy != self.cache_policy;
        let options_changed = metadata.options != self.options;
        if policy_changed || options_changed {
            self.forget_cached_projections(&mut transport.render_cache.borrow_mut());
        }
        if policy_changed || (self.cache_policy == PageCachePolicy::FileTree && options_changed) {
            transport
                .file_cache
                .borrow_mut()
                .forget_page(self.position.page_id);
            if policy_changed {
                self.cache_policy = metadata.cache_policy;
                self.rows = PageRows::default();
            }
            if update.output.display.is_none() {
                self.revalidate_file_rows();
                return true;
            }
        }
        false
    }

    fn settle_list_filter(&mut self, update: &ResourceUpdate, rows_settled: bool) {
        if let Some(subscription) = &mut self.subscription
            && subscription.filter_pending
        {
            let failed = update.output.display.is_none()
                && update
                    .output
                    .requests
                    .iter()
                    .any(|request| matches!(request, HostRequest::Error { .. }));
            if rows_settled || failed {
                subscription.filter_pending = false;
            }
        }
    }

    fn apply_list_publication(
        &mut self,
        update: &mut ResourceUpdate,
        transport: &PageTransport,
        height: u16,
    ) -> ListPublication {
        let mut retry_rows = self.apply_list_metadata(update, transport);
        let mut file_directories = None;
        let mut deferred_selection = None;
        let mut cache = transport.render_cache.borrow_mut();
        let had_local_git_files = self.has_local_git_files();
        let local_git_files =
            transport.git_worktree.borrow().is_loaded() && self.prepare_git_files();
        let workspace_search = if self.cache_policy == PageCachePolicy::Rows {
            update.output.workspace_search.take()
        } else {
            None
        };
        if workspace_search.is_none()
            && update.output.display.is_some()
            && matches!(self.rows, PageRows::WorkspaceSearch(_))
        {
            self.rows = PageRows::default();
        }
        let local_items = local_git_files || workspace_search.is_some();
        let mut rows_unchanged = local_items;
        if local_git_files {
            update.output.selection = None;
            update.cache.rows = None;
            if let Some(display) = update.output.display.as_mut() {
                display.rows.clear();
                display.status_data = Value::Null;
            }
        }
        let mut show_preview = !self.has_deferred_file_selection()
            && !((local_git_files || self.has_local_file_rows())
                && self.filter_edit.is_some()
                && self.preview_primary != self.position.selection.primary)
            && !(had_local_git_files && self.position.selection.primary.is_none());
        if !local_items && let Some(display) = &mut update.output.display {
            if let Some(rows) = update.cache.rows.take() {
                match cache.fill_rows(self, display, rows) {
                    RowsProjection::Received => {}
                    RowsProjection::Unchanged => rows_unchanged = true,
                    RowsProjection::Missing => {
                        display.loading = true;
                        retry_rows = true;
                    }
                }
            } else if !display.loading || !display.rows.is_empty() {
                self.visible_rows = None;
            }
        }
        match self.receive_file_rows(update, &mut transport.file_cache.borrow_mut()) {
            FileRowsUpdate::None => {}
            FileRowsUpdate::Missing => retry_rows = true,
            FileRowsUpdate::Selection(navigation) => deferred_selection = Some(navigation),
            FileRowsUpdate::Directories(paths) => file_directories = Some(paths),
        }
        let settled_empty_file_rows = self.cache_policy.uses_file_tree()
            && !retry_rows
            && update
                .output
                .display
                .as_ref()
                .is_some_and(|display| !display.loading && display.rows.is_empty())
            && update
                .output
                .selection
                .as_ref()
                .is_some_and(|selection| selection.primary.is_none());
        let rows_settled = !retry_rows
            && update
                .output
                .display
                .as_ref()
                .is_some_and(|display| !display.loading);
        self.settle_list_filter(update, rows_settled);
        self.apply_projection(update, height, rows_unchanged);
        if let Some(search) = workspace_search {
            self.receive_workspace_search(search, height);
        }
        if rows_settled
            && let Some(anchors) = self.pending_filter_anchors.take()
            && self.restore_item_anchors(anchors, height)
        {
            deferred_selection = Some(ItemNavigation::Jump);
            show_preview = false;
        }
        let next_event = deferred_selection
            .map(|navigation| ResourceEvent::Select { navigation })
            .or_else(|| file_directories.map(|paths| ResourceEvent::FileDirectories { paths }))
            .or_else(|| retry_rows.then_some(ResourceEvent::Resize));
        ListPublication {
            show_preview,
            settled_empty_file_rows,
            next_event,
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The publication applies rows and selection from one resource update before reconciling scroll and any preview focus waiting on that generation."
    )]
    fn apply_projection(&mut self, update: &mut ResourceUpdate, height: u16, rows_unchanged: bool) {
        let output = &mut update.output;
        if let Some(metadata) = update.metadata.take() {
            self.document_scoped = update.document_scoped;
            self.identity = Some(PageIdentity {
                view_id: metadata.view_id,
                buffer_id: metadata.buffer_id,
            });
            self.options = metadata.options;
        }
        if let Some(modified) = output.modified {
            self.transport
                .set_modified(self.position.model_id(), modified);
        }

        let waiting_for_rows = !rows_unchanged
            && output.display.as_ref().is_some_and(|display| {
                display.loading && (display.rows.is_empty() || self.filter_pending())
            });
        if waiting_for_rows && !self.display.rows.is_empty() {
            if self.filter_pending() {
                self.visible_rows = None;
            }
            let display = output.display.as_mut().unwrap();
            self.display.loading = display.loading;
            self.display.status = std::mem::take(&mut display.status);
        } else {
            let sidebar_rows_changed = !rows_unchanged
                && output.display.is_some()
                && self.cache_policy
                    == PageCachePolicy::GitFiles(zess_plugin::GitFilePage::Sidebar);
            let previous_sidebar_row = if sidebar_rows_changed
                && let Some(id) = self.position.selection.primary.as_ref()
            {
                self.display.rows.iter().position(|row| &row.id == id)
            } else {
                None
            };
            if let Some(mut display) = output.display.take() {
                if self.jump.is_some()
                    && (display.header != self.display.header
                        || !rows_unchanged
                            && !display.rows.iter().map(|row| &row.id).eq(self
                                .display
                                .rows
                                .iter()
                                .map(|row| &row.id)))
                {
                    self.jump = None;
                }
                let measure =
                    !rows_unchanged || display.column_alignment != self.display.column_alignment;
                if rows_unchanged {
                    display.rows = std::mem::take(&mut self.display.rows);
                }
                self.display = display;
                let subscription = self
                    .subscription
                    .as_mut()
                    .expect("page projections belong to an active subscription");
                subscription.item_source_revision = output.item_source_revision;
                if measure {
                    self.measure_display();
                }
            }
            if let Some(selection) = output.selection.take()
                && (!waiting_for_rows || self.position.selection.primary.is_none())
            {
                let moved = selection.primary != self.position.selection.primary;
                self.position.selection = selection;
                if moved {
                    if self.is_git() {
                        self.preview_selection_pending();
                    }
                    if self.position.source.kind.as_str() != "git-sidebar" {
                        self.subscription
                            .as_mut()
                            .unwrap()
                            .cancel_source_navigation();
                    } else if let Some(subscription) = &mut self.subscription {
                        subscription.reconcile_source_navigation(
                            self.position.selection.primary.as_deref(),
                        );
                    }
                    if matches!(self.preview_focus, PreviewFocus::Requested(generation) | PreviewFocus::RequestedCommitDiff(generation) if generation == update.generation)
                    {
                        self.preview_focus = PreviewFocus::Local(update.generation);
                    }
                }
                if (moved || sidebar_rows_changed)
                    && let Some(row) = self
                        .display
                        .rows
                        .iter()
                        .position(|r| Some(&r.id) == self.position.selection.primary.as_ref())
                    && (moved || previous_sidebar_row != Some(row))
                {
                    self.position.scroll = zess_ui::scroll_with_margin(
                        self.position.scroll,
                        row,
                        self.item_rows(height).len(),
                        5,
                    );
                }
            }
        }
    }

    fn apply_preview_request(
        &mut self,
        request: HostRequest,
        width: u16,
        height: u16,
        generation: u64,
        patch_revision: Option<u64>,
    ) -> Option<HostRequest> {
        match request {
            HostRequest::PreviewGroup {
                panes,
                layout,
                focus,
            } => {
                let loading = panes.iter().any(zess_plugin::PreviewPane::loading);
                // Resize can supersede the first focused reply while the same diff is opening.
                let focus = if !loading
                    && matches!(self.preview_focus, PreviewFocus::RequestedCommitDiff(current) if current == generation)
                    && let [
                        zess_plugin::PreviewPane::View {
                            content: zess_plugin::PreviewContent::GitDiff { diff },
                            ..
                        },
                    ] = panes.as_slice()
                    && let zess_git::DiffSource::Commit { commit } = &diff.source
                    && Some(commit) == self.position.selection.primary.as_ref()
                {
                    self.preview_focus = PreviewFocus::Automatic;
                    true
                } else {
                    focus && self.can_focus_preview(generation)
                };
                let has_selected_preview = self.has_selected_preview(width, height);
                if loading && self.position.source.kind.as_str() == "git" {
                    if self.previews.retains_stale_content() {
                        self.previews.set_pending_layout(panes, layout);
                    } else if self.preview_primary != self.position.selection.primary {
                        self.previews.replace(panes, layout, false);
                    }
                    self.preview_pending();
                    return None;
                }
                if loading && (has_selected_preview || self.previews.retains_stale_content()) {
                    if focus && has_selected_preview {
                        self.previews.focus();
                    }
                    self.preview_pending();
                    return None;
                }
                self.subscription.as_mut().unwrap().patch_revision = patch_revision;
                self.visible_preview = None;
                self.previews.replace(panes, layout, focus);
                if !loading {
                    self.own_preview();
                }
            }
            HostRequest::Preview {
                path,
                content,
                focus,
            } => {
                self.subscription.as_mut().unwrap().patch_revision = None;
                let focus = focus && self.can_focus_preview(generation);
                self.visible_preview = None;
                self.previews.single(path, content, focus);
                self.own_preview();
            }
            HostRequest::PreviewPending => {
                self.preview_pending();
                if self.is_git() && self.position.selection.primary.is_some() {
                    self.previews.ensure_loading_pane();
                }
            }
            HostRequest::ConfigurePreview { header, key_scope } => {
                self.previews.configure(&header, key_scope.as_deref());
            }
            request => return Some(request),
        }
        None
    }
}

impl PageTransport {
    fn set_modified(&self, model: PageId, modified: bool) {
        let mut models = self.modified_models.borrow_mut();
        if modified {
            models.insert(model);
        } else {
            models.remove(&model);
        }
    }

    fn apply_git_worktree(
        &self,
        workspace: &str,
        update: &mut ResourceUpdate,
        cache_policy: PageCachePolicy,
    ) -> GitWorktreeChanges {
        let mut git_worktree_changes = GitWorktreeChanges::default();
        if let Some(inventory) = update.output.git_worktree.take() {
            let policy = update
                .metadata
                .as_ref()
                .map_or(cache_policy, |metadata| metadata.cache_policy);
            let git_rows = matches!(policy, PageCachePolicy::GitFiles(_));
            let mut worktree = self.git_worktree.borrow_mut();
            if matches!(inventory, zess_git::GitWorktreeUpdate::Snapshot(_)) {
                worktree.release_recovery(update.subscription_id);
            }
            git_worktree_changes.comparisons = worktree.comparison_changes(&inventory);
            match worktree.receive(workspace, inventory) {
                WorktreePublication::Applied(change) => {
                    git_worktree_changes.inventory = Some(change);
                }
                WorktreePublication::Stale => {
                    if git_rows {
                        update.output.display = None;
                    }
                    update.output.requests.retain(|request| {
                        !matches!(request, HostRequest::RefreshGitComparisons { .. })
                    });
                }
                WorktreePublication::Gap if git_rows => update.output.display = None,
                WorktreePublication::Gap | WorktreePublication::Current => {}
            }
            drop(worktree);
            self.request_git_worktree(update.subscription_id);
        }
        git_worktree_changes
    }
}

impl Pages {
    fn discard_document(&mut self, document: &PageDocument) {
        if document.fullscreen {
            self.actions.push(CommandAction::ClosePageDocument {
                buffer_id: document.buffer_id,
                force: false,
            });
        }
    }

    fn apply_publication_requests(
        &mut self,
        update: &mut ResourceUpdate,
        show_preview: bool,
        settled_empty_file_rows: bool,
    ) -> (Vec<HostRequest>, bool) {
        if !show_preview {
            // Preserve one-time effects even when the projection refers to an older selection.
            update.output.requests.retain(|request| {
                !matches!(
                    request,
                    HostRequest::PreviewGroup { .. }
                        | HostRequest::Preview { .. }
                        | HostRequest::PreviewPending
                        | HostRequest::ConfigurePreview { .. }
                )
            });
        }
        let requests = std::mem::take(&mut update.output.requests);
        let last_preview = requests.iter().rposition(|request| {
            matches!(
                request,
                HostRequest::PreviewGroup { .. }
                    | HostRequest::Preview { .. }
                    | HostRequest::PreviewPending
            )
        });
        let mut preview = show_preview.then(|| update.cache.preview.take()).flatten();
        if settled_empty_file_rows && last_preview.is_none() && preview.is_none() {
            let page = self
                .stack
                .last_mut()
                .expect("the accepted publication should still have a current page");
            page.visible_preview = None;
            page.previews.clear_file_preview();
        }
        let preview_index = preview
            .as_ref()
            .map(|preview| preview.request_index.min(requests.len()));
        let mut retry_preview = false;
        let mut unhandled = Vec::new();
        let effects = requests.into_iter().map(Some).chain([None]);
        for (index, request) in effects.enumerate() {
            // A navigation effect can retire the target before the rest of its output is drained.
            let Some(page) = self
                .stack
                .last_mut()
                .filter(|page| page.subscription_id() == Some(update.subscription_id))
            else {
                break;
            };
            if preview_index == Some(index) {
                let confirmed = self.transport.render_cache.borrow_mut().confirm_preview(
                    page,
                    preview.take().unwrap(),
                    self.width,
                    self.height,
                    update.generation,
                );
                if confirmed && last_preview.is_none_or(|last| last < index) {
                    page.subscription.as_mut().unwrap().patch_revision = update.patch_revision;
                } else if !confirmed {
                    page.preview_pending();
                    retry_preview = true;
                }
            }
            let Some(request) = request else {
                break;
            };
            let last = last_preview == Some(index) && preview_index.is_none_or(|at| at <= index);
            let Some(request) = page.apply_preview_request(
                request,
                self.width,
                self.height,
                update.generation,
                last.then_some(update.patch_revision).flatten(),
            ) else {
                continue;
            };
            match request {
                HostRequest::SetMode { mode } => {
                    page.position.mode = page.transport.identities.intern_mode(&mode);
                }
                HostRequest::Schedule { .. } => {}
                request => {
                    if !self.request(&request, 1) {
                        unhandled.push(request);
                    }
                }
            }
        }
        (unhandled, retry_preview)
    }

    fn apply_background_update(&mut self, update: &ResourceUpdate) {
        if let Some(modified) = update.output.modified
            && let Some(&(_, model)) = self
                .transport
                .covered_subscriptions
                .borrow()
                .values()
                .find(|(subscription, _)| *subscription == update.subscription_id)
        {
            self.transport.set_modified(model, modified);
        }
        if let Some(document) = &update.document {
            self.discard_document(document);
        }
    }

    pub(crate) fn apply(&mut self, mut update: ResourceUpdate) -> PagePublication {
        if let ResourceUpdateKind::ProjectSymbols(symbols) = update.kind {
            if self.subscription() == Some(update.subscription_id) {
                self.receive_project_symbols(symbols);
            }
            return PagePublication::default();
        }
        if matches!(update.kind, ResourceUpdateKind::SubscriptionRejected) {
            if self.subscription() != Some(update.subscription_id) {
                return PagePublication::default();
            }
            self.release(false);
            self.navigated = true;
            let page = self.stack.pop().unwrap();
            if page.multi_buffer().is_none() {
                self.cached.push(page);
            }
            self.subscribe();
            return PagePublication {
                requests: update.output.requests,
                ..PagePublication::default()
            };
        }
        let Some((page, reply)) = self.stack.last_mut().and_then(|page| {
            let reply = page
                .subscription
                .as_mut()?
                .accept(&update, page.position.selection.primary.as_deref())?;
            Some((page, reply))
        }) else {
            self.apply_background_update(&update);
            return PagePublication::default();
        };
        if matches!(reply, PageReply::SourceNavigation) {
            return PagePublication {
                requests: update.output.requests,
                document: update.document,
                git_comparison: match update.kind {
                    ResourceUpdateKind::GitComparison(outcome) => Some(outcome),
                    _ => None,
                },
                git_worktree_changes: GitWorktreeChanges::default(),
            };
        }
        let git_worktree_changes =
            self.transport
                .apply_git_worktree(&self.workspace, &mut update, page.cache_policy);
        let current_projection = matches!(reply, PageReply::Projection);
        let ListPublication {
            show_preview,
            settled_empty_file_rows,
            next_event,
        } = if current_projection {
            page.apply_list_publication(&mut update, &self.transport, self.height)
        } else {
            ListPublication::default()
        };
        let (requests, retry_preview) =
            self.apply_publication_requests(&mut update, show_preview, settled_empty_file_rows);
        if current_projection
            && let Some(page) = self
                .stack
                .last_mut()
                .filter(|page| page.subscription_id() == Some(update.subscription_id))
            && let Some(preview) = &page.position.preview
            && !page.previews.retains_stale_content()
            && page.previews.restore(preview)
        {
            page.position.preview = None;
        }
        if self.subscription() == Some(update.subscription_id) {
            if self
                .stack
                .last()
                .is_some_and(|page| matches!(page.cache_policy, PageCachePolicy::GitFiles(_)))
            {
                self.refresh_git_files();
            }
            match (next_event, retry_preview) {
                (Some(ResourceEvent::Resize) | None, true) => self.update(ResourceEvent::Refresh),
                (Some(event), _) => self.update(event),
                (None, false) if show_preview => {
                    self.request_live_diff(false);
                }
                (None, false) => {}
            }
        }
        let mut document = update.document;
        if self.subscription() != Some(update.subscription_id)
            && let Some(discarded) = document.take()
        {
            self.discard_document(&discarded);
        }
        PagePublication {
            requests,
            document,
            git_comparison: None,
            git_worktree_changes,
        }
    }
}

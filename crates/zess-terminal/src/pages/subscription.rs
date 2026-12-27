use super::*;

enum SourceNavigationTarget {
    SelectedItem(Option<Box<ItemJumpOrigin>>),
    ExplicitComparison,
}

impl SourceNavigationTarget {
    fn matches(&self, primary: Option<&str>) -> bool {
        match self {
            Self::SelectedItem(item) => {
                item.as_ref()
                    .and_then(|item| item.selection.primary.as_deref())
                    == primary
            }
            Self::ExplicitComparison => true,
        }
    }
}

struct PendingSourceNavigation {
    generation: u64,
    fullscreen: bool,
    target: SourceNavigationTarget,
}

pub(super) struct PageSubscription {
    pub(super) id: u64,
    pub(super) item_source_revision: Option<ItemSourceRevision>,
    generation: u64,
    source_navigation: Option<PendingSourceNavigation>,
    pub(super) filter_pending: bool,
}

pub(super) enum PageReply {
    SourceNavigation(Option<ItemJumpOrigin>),
    Projection,
    Effects,
}

impl PageSubscription {
    const fn new(id: u64) -> Self {
        Self {
            id,
            item_source_revision: None,
            generation: 0,
            source_navigation: None,
            filter_pending: false,
        }
    }

    pub(super) const fn advance(&mut self) -> u64 {
        self.generation += 1;
        self.generation
    }

    pub(super) fn accept(
        &mut self,
        update: &ResourceUpdate,
        primary: Option<&str>,
    ) -> Option<PageReply> {
        if self.id != update.subscription_id {
            return None;
        }
        if matches!(
            update.kind,
            ResourceUpdateKind::SourceNavigation | ResourceUpdateKind::GitComparison(_)
        ) {
            let pending = self.source_navigation.as_ref()?;
            if pending.generation != update.generation {
                return None;
            }
            let pending = self.source_navigation.take()?;
            if !pending.target.matches(primary) {
                return None;
            }
            let origin = match pending.target {
                SourceNavigationTarget::SelectedItem(item) => item.map(|item| *item),
                SourceNavigationTarget::ExplicitComparison => None,
            };
            return Some(PageReply::SourceNavigation(origin));
        }
        match update.generation.cmp(&self.generation) {
            std::cmp::Ordering::Greater => None,
            std::cmp::Ordering::Equal => Some(PageReply::Projection),
            std::cmp::Ordering::Less => Some(PageReply::Effects),
        }
    }

    pub(super) fn cancel_source_navigation(&mut self) {
        self.source_navigation = None;
    }

    pub(super) fn reconcile_source_navigation(&mut self, primary: Option<&str>) {
        if self
            .source_navigation
            .as_ref()
            .is_some_and(|pending| !pending.target.matches(primary))
        {
            self.cancel_source_navigation();
        }
    }

    pub(super) fn cancel_fullscreen_navigation(&mut self) {
        if self
            .source_navigation
            .as_ref()
            .is_some_and(|pending| pending.fullscreen)
        {
            self.source_navigation = None;
        }
    }
}

impl Page {
    fn record_update(&mut self, event: &ResourceEvent) -> Option<u64> {
        let navigation = match event {
            ResourceEvent::OpenSource { fullscreen, .. }
            | ResourceEvent::CommitSource { fullscreen, .. } => {
                let origin = self.item_jump_origin(&self.position.selection);
                Some((
                    *fullscreen,
                    SourceNavigationTarget::SelectedItem(origin.map(Box::new)),
                ))
            }
            ResourceEvent::OpenGitComparison { .. } | ResourceEvent::OpenGitSymbol { .. } => {
                Some((false, SourceNavigationTarget::ExplicitComparison))
            }
            _ => None,
        };
        let subscription = self.subscription.as_mut()?;
        if !matches!(event, ResourceEvent::Register) {
            subscription.advance();
        }
        if matches!(event, ResourceEvent::FilterChanged) {
            subscription.filter_pending = true;
        }
        if let Some((fullscreen, target)) = navigation {
            subscription.source_navigation = Some(PendingSourceNavigation {
                generation: subscription.generation,
                fullscreen,
                target,
            });
        } else if event.supersedes_source_navigation()
            && self.position.source.kind.as_str() != "git-sidebar"
        {
            subscription.cancel_source_navigation();
        } else {
            subscription.reconcile_source_navigation(self.position.selection.primary.as_deref());
        }
        Some(subscription.id)
    }

    pub(super) fn generation(&self) -> u64 {
        self.subscription
            .as_ref()
            .map_or(0, |subscription| subscription.generation)
    }

    pub(super) fn subscription_id(&self) -> Option<u64> {
        self.subscription
            .as_ref()
            .map(|subscription| subscription.id)
    }

    pub(super) fn command_input(&self, register: Option<char>) -> PageCommandInput {
        PageCommandInput {
            generation: self.generation(),
            selection: self.position.selection.clone(),
            item_source_revision: self
                .subscription
                .as_ref()
                .and_then(|subscription| subscription.item_source_revision),
            register,
        }
    }

    pub(super) fn command_target(&self, register: Option<char>) -> Option<CommandTarget> {
        Some(CommandTarget::Page {
            subscription_id: self.subscription_id()?,
            input: self.command_input(register),
        })
    }

    pub(super) fn input(&self, width: u16, height: u16, focused: bool) -> PageInput {
        PageInput {
            generation: self.generation(),
            selection: self.verified_file_selection().clone(),
            register: self.register.selected(),
            mode: self
                .transport
                .identities
                .mode_name(self.position.mode)
                .to_string(),
            filter: self.position.filter.clone(),
            source_buffer: self.position.source_buffer,
            width: if self.previews.snapshot().is_some() {
                usize::from(width.saturating_sub(1)) / 2
            } else {
                usize::from(width)
            },
            active: focused && self.previews.scope().is_none(),
            preview_width: usize::from(width) / 2,
            preview_height: usize::from(height.saturating_sub(1)),
        }
    }

    pub(super) fn update(
        &mut self,
        event: ResourceEvent,
        width: u16,
        height: u16,
        focused: bool,
    ) -> Option<ClientMessage> {
        if let ResourceEvent::Select { navigation } = &event {
            self.pending_filter_anchors = None;
            self.preview_selection_pending();
            if self.defer_file_selection(*navigation) {
                if let Some(subscription) = &mut self.subscription {
                    subscription.cancel_source_navigation();
                }
                return None;
            }
        }
        let subscription_id = self.record_update(&event)?;
        let current = self.generation();
        if matches!(event, ResourceEvent::Resize)
            && let PreviewFocus::Local(generation)
            | PreviewFocus::Requested(generation)
            | PreviewFocus::RequestedCommitDiff(generation) = &mut self.preview_focus
            && *generation + 1 == current
        {
            *generation = current;
        }
        Some(ClientMessage::Resource {
            request: ResourceRequest::Update {
                subscription_id,
                input: self.input(width, height, focused),
                event,
            },
        })
    }
}

impl PageTransport {
    pub(super) fn release_covered(&self, page_id: PageId) {
        if let Some((subscription_id, _)) = self.covered_subscriptions.borrow_mut().remove(&page_id)
        {
            self.requests.borrow_mut().push(ClientMessage::Resource {
                request: ResourceRequest::Release { subscription_id },
            });
        }
    }
}

impl Pages {
    pub(super) fn subscribe(&mut self) {
        if self.suspended {
            return;
        }
        let Some(page) = self.stack.last_mut() else {
            return;
        };
        page.prepare_outline(&self.transport.outline_backend.borrow());
        if page.has_document_outline() || matches!(page.rows, PageRows::LocalItems) {
            return;
        }
        page.forget_cached_projections(&mut self.transport.render_cache.borrow_mut());
        let subscription_id = allocate_id(&self.transport.subscription);
        if let Some(previous) = &page.subscription {
            self.transport
                .git_worktree
                .borrow_mut()
                .release_recovery(previous.id);
        }
        self.transport.release_covered(page.position.page_id);
        page.subscription = Some(PageSubscription::new(subscription_id));
        page.preview_focus = PreviewFocus::Automatic;
        page.identity = None;
        page.revalidate_file_rows();
        page.previews.pending();
        if let PageRows::WorkspaceSearch(search) = &mut page.rows {
            search.resubscribe();
        }
        let request = if let Some(project) = page.multi_buffer() {
            let request = project.request(subscription_id);
            page.display.loading = true;
            request
        } else {
            ResourceRequest::Subscribe {
                subscription_id,
                page_id: page.position.page_id,
                clone_from: page.position.clone_from,
                source: page.position.source.clone(),
                input: page.input(self.width, self.height, !self.inactive),
            }
        };
        self.transport
            .requests
            .borrow_mut()
            .push(ClientMessage::Resource { request });
    }

    pub(crate) fn command_result_subscription(&self, page_id: PageId, origin: u64) -> Option<u64> {
        let page = self.stack.last()?;
        if page.position.page_id != page_id || origin < page.activated_at {
            return None;
        }
        page.subscription_id()
    }

    pub(crate) fn covers(&self, page_id: PageId) -> bool {
        self.stack
            .iter()
            .chain(self.inactive_tabs.values().flatten())
            .any(|page| page.position.page_id == page_id && page.subscription.is_none())
    }

    pub(super) fn cover(&mut self) {
        self.abort_filter();
        let Some(page) = self.stack.last_mut() else {
            return;
        };
        let track_changes = matches!(page.rows, PageRows::Plugin(_) | PageRows::WorkspaceFiles(_))
            && !page.is_git()
            && !matches!(page.cache_policy, PageCachePolicy::GitSidebar)
            && page.position.source.kind.as_str() != zess_plugin::OUTLINE;
        if !track_changes {
            self.release(false);
            return;
        }
        // Releasing a subscription also drops any unpublished model changes in the session.
        if let Some(subscription) = page.subscription.take() {
            self.transport.covered_subscriptions.borrow_mut().insert(
                page.position.page_id,
                (subscription.id, page.position.model_id()),
            );
        }
    }

    pub(crate) fn reconnect(&mut self) {
        self.transport.covered_subscriptions.borrow_mut().clear();
        self.abort_filter();
        self.subscribe();
    }

    pub(super) fn release(&mut self, discard: bool) {
        self.abort_filter();
        if let Some(page) = self.stack.last_mut() {
            if page.has_document_outline() {
                return;
            }
            page.forget_cached_projections(&mut self.transport.render_cache.borrow_mut());
            let subscription = page.subscription.take();
            if let Some(subscription) = &subscription {
                self.transport
                    .git_worktree
                    .borrow_mut()
                    .release_recovery(subscription.id);
            }
            if page.multi_buffer().is_some()
                && let Some(subscription) = &subscription
            {
                self.transport.cancel_project_symbols(subscription.id);
            }
            let request = if discard && page.multi_buffer().is_none() {
                self.transport
                    .file_cache
                    .borrow_mut()
                    .forget_page(page.position.page_id);
                ResourceRequest::Discard {
                    page_id: page.position.page_id,
                }
            } else if let Some(subscription) = subscription {
                ResourceRequest::Release {
                    subscription_id: subscription.id,
                }
            } else {
                return;
            };
            self.transport
                .requests
                .borrow_mut()
                .push(ClientMessage::Resource { request });
        }
    }

    pub(crate) fn discard_stack_page(
        &mut self,
        position: &PagePosition,
        last_model_view: bool,
        subscribed_copy: bool,
    ) {
        let page_id = position.page_id;
        self.transport.release_covered(page_id);
        for child in position.inactive_tabs.iter().flat_map(|tab| &tab.stack) {
            self.discard_stack_page(child, false, true);
        }
        self.transport.file_cache.borrow_mut().forget_page(page_id);
        self.transport
            .render_cache
            .borrow_mut()
            .forget_page(page_id);

        // A hidden copy may not have subscribed yet. Keep its source model alive.
        if !last_model_view {
            if subscribed_copy {
                self.transport
                    .requests
                    .borrow_mut()
                    .push(ClientMessage::Resource {
                        request: ResourceRequest::Discard { page_id },
                    });
            }
            return;
        }
        let model = position.model_id();
        self.mark_stack_page_saved(model);
        self.transport
            .requests
            .borrow_mut()
            .push(ClientMessage::Resource {
                request: ResourceRequest::DiscardModel { model },
            });
    }

    pub(crate) fn discard(self) {
        let mut cache = self.transport.file_cache.borrow_mut();
        let requests = self
            .stack
            .iter()
            .chain(&self.cached)
            .chain(self.inactive_tabs.values().flatten())
            .filter(|page| !page.has_document_outline())
            .map(|page| {
                let page_id = page.position.page_id;
                self.transport
                    .covered_subscriptions
                    .borrow_mut()
                    .remove(&page_id);
                cache.forget_page(page_id);
                if let Some(subscription) = page.subscription_id() {
                    self.transport
                        .git_worktree
                        .borrow_mut()
                        .release_recovery(subscription);
                }
                let request = if page.multi_buffer().is_some()
                    && let Some(subscription_id) = page.subscription_id()
                {
                    self.transport.cancel_project_symbols(subscription_id);
                    ResourceRequest::Release { subscription_id }
                } else {
                    ResourceRequest::Discard { page_id }
                };
                ClientMessage::Resource { request }
            })
            .collect::<Vec<_>>();
        self.transport.requests.borrow_mut().extend(requests);
    }
}

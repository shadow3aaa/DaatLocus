//! Agent activity inside a conversation: Router notices delivered to this
//! conversation, sandbox requests and PR comments awaiting you.
use crate::{host::with_backend, res::I18N};
use dl_backend::{
    Actor, Backend, GithubIssueState, GithubMergeMethod, GithubWriteDraft, GithubWriteOperation,
    GithubWritePage, GithubWriteStatus, GithubWriteView, PermissionApplication, PermissionResource,
    agent_routing::{ActionKey, ActionStage, Channel, ConversationNotice, Decision, Notice},
};
use std::sync::Arc;
use tessera_components::{
    alignment::CrossAxisAlignment,
    column::column,
    md3::{
        button::{ButtonVariant, button},
        icon::icon,
        material_icons::outlined,
        surface::surface,
        text::text,
        theme::MaterialTheme,
    },
    row::row,
    spacer::spacer,
};
use tessera_foundation::modifier::{ModifierExt as _, SemanticsArgs};
use tessera_ui::{Callback, Dp, Modifier, State, accesskit::Role, remember, tessera, use_context};

const NOTICE_LIMIT: u32 = 32;

/// A PR comment the agent wants to post, waiting for your approval.
#[derive(Clone, PartialEq)]
pub(crate) struct CommentDraft {
    pub key: ActionKey,
    pub text: String,
}

#[derive(Clone, Default)]
pub(crate) struct Activity {
    pub notices: Vec<Arc<ConversationNotice>>,
    pub requests: Vec<PermissionApplication>,
    pub comment: Option<CommentDraft>,
}

/// One bounded read of everything the conversation shows besides messages.
pub(crate) fn activity(backend: &mut Backend, core: Actor) -> Activity {
    let mut notices = Vec::new();
    let mut after = None;
    // Newest page last: follow the cursor to the end of the inbox.
    loop {
        let Ok(page) = backend.conversation_notices(core, after, NOTICE_LIMIT) else {
            break;
        };
        let full = page.len() == NOTICE_LIMIT as usize;
        after = page.last().map(|n| n.key);
        notices.extend(page.into_iter().map(Arc::new));
        if !full {
            break;
        }
    }
    let keep = notices.len().saturating_sub(NOTICE_LIMIT as usize);
    notices.drain(..keep);
    let mut requests = Vec::new();
    let mut after = 0;
    for _ in 0..16 {
        let Ok(page) = backend.worker_permission_reviews(core, after, 32) else {
            break;
        };
        let full = page.len() == 32;
        after = page.last().map_or(after, |a| a.id);
        requests.extend(page.into_iter().filter(|a| a.approved.is_none()));
        if !full {
            break;
        }
    }
    let comment = backend
        .agent_router(core)
        .head_action()
        .ok()
        .flatten()
        .and_then(|row| match row.decision {
            Decision::Tell {
                kind,
                channel: Channel::PullComment,
                text,
            } if row.stage == ActionStage::Pending
                && row.issued_at.is_none()
                && kind != Notice::Progress =>
            {
                Some(CommentDraft { key: row.key, text })
            }
            _ => None,
        });
    Activity {
        notices,
        requests,
        comment,
    }
}

#[derive(Clone, Default)]
pub(crate) struct GithubPager {
    view: GithubWriteView,
    cursors: Vec<u64>,
    pub page: Arc<GithubWritePage>,
    error: bool,
}

impl GithubPager {
    pub fn refresh(&mut self, backend: &Backend, core: Actor) {
        match backend.github_write_draft_page(core, self.view, self.cursors.last().copied()) {
            Ok(page) => {
                self.page = Arc::new(page);
                self.error = false;
            }
            Err(_) => {
                self.page = Arc::default();
                self.error = true;
            }
        }
    }
}

#[tessera]
pub(crate) fn github_page_controls(core: Actor, pager: State<GithubPager>) {
    let current = pager.get();
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let change = move |update: fn(&mut GithubPager)| {
        let mut next = pager.get();
        update(&mut next);
        if with_backend(|b| {
            next.refresh(b, core);
            Ok(())
        })
        .is_err()
        {
            next.page = Arc::default();
            next.error = true;
        }
        pager.set(next);
    };
    column().children(move || {
        row()
            .cross_axis_alignment(CrossAxisAlignment::Center)
            .children(move || {
                for (view, key) in [
                    (GithubWriteView::Pending, "github-writes-pending"),
                    (GithubWriteView::History, "github-writes-history"),
                ] {
                    button()
                        .variant(if view == current.view {
                            ButtonVariant::Tonal
                        } else {
                            ButtonVariant::Text
                        })
                        .on_click(move || {
                            change(match view {
                                GithubWriteView::Pending => |p| {
                                    p.view = GithubWriteView::Pending;
                                    p.cursors.clear();
                                },
                                GithubWriteView::History => |p| {
                                    p.view = GithubWriteView::History;
                                    p.cursors.clear();
                                },
                            })
                        })
                        .child(move || text(I18N.text(key)));
                }
            });
        if current.error
            || (current.page.drafts.is_empty() && current.view == GithubWriteView::History)
        {
            text(I18N.text(if current.error {
                "github-writes-unavailable"
            } else {
                "github-writes-empty"
            }))
            .style(theme.typography.body_medium)
            .color(theme.color_scheme.on_surface_variant);
        }
    });
}

#[tessera]
pub(crate) fn github_page_navigation(core: Actor, pager: State<GithubPager>) {
    let (has_prev, next_before) = pager.with(|p| (!p.cursors.is_empty(), p.page.next_before));
    if !has_prev && next_before.is_none() {
        return;
    }
    let change = move |forward: bool| {
        let mut next = pager.get();
        if forward {
            let Some(before) = next.page.next_before else {
                return;
            };
            next.cursors.push(before);
        } else {
            next.cursors.pop();
        }
        if with_backend(|b| {
            next.refresh(b, core);
            Ok(())
        })
        .is_err()
        {
            return;
        }
        pager.set(next);
    };
    row().children(move || {
        button()
            .variant(ButtonVariant::Text)
            .enabled(has_prev)
            .on_click(move || change(false))
            .child(|| text(I18N.text("page-previous")));
        button()
            .variant(ButtonVariant::Text)
            .enabled(next_before.is_some())
            .on_click(move || change(true))
            .child(|| text(I18N.text("page-next")));
    });
}

fn github_write_label(op: &GithubWriteOperation) -> String {
    use GithubWriteOperation::*;
    let named = |key, n: u64| I18N.format(key, [("number", n.to_string().into())]);
    match op {
        IssueComment { number, .. } => named("github-write-issue-comment", *number),
        PullComment { number, .. } => named("github-write-pull-comment", *number),
        CreateIssue { .. } => I18N.text("github-write-create-issue"),
        UpdateIssue { number, .. } => named("github-write-update-issue", *number),
        CreatePull { .. } => I18N.text("github-write-create-pull"),
        MergePull { number, .. } => named("github-write-merge-pull", *number),
        Api { .. } => I18N.text("github-write-api"),
        Clone { .. } => I18N.text("github-write-clone"),
    }
}

fn github_write_fields(op: &GithubWriteOperation) -> Vec<(&'static str, String)> {
    use GithubWriteOperation::*;
    let body = |text: &str| {
        if text.is_empty() {
            I18N.text("github-write-empty-body")
        } else {
            text.to_owned()
        }
    };
    match op {
        IssueComment { body: text, .. } | PullComment { body: text, .. } => {
            vec![("github-write-body", body(text))]
        }
        CreateIssue { title, body: text } => vec![
            ("github-write-title", title.clone()),
            ("github-write-body", body(text)),
        ],
        UpdateIssue {
            title,
            body: text,
            state,
            ..
        } => {
            let mut fields = Vec::new();
            if let Some(title) = title {
                fields.push(("github-write-title", title.clone()));
            }
            if let Some(text) = text {
                fields.push(("github-write-body", body(text)));
            }
            if let Some(state) = state {
                fields.push((
                    "github-write-state",
                    I18N.text(match state {
                        GithubIssueState::Open => "github-write-open",
                        GithubIssueState::Closed => "github-write-closed",
                    }),
                ));
            }
            fields
        }
        CreatePull {
            head,
            base,
            title,
            body: text,
            draft,
        } => vec![
            ("github-write-branches", format!("{head} → {base}")),
            (
                "github-write-state",
                I18N.text(if *draft {
                    "github-write-draft"
                } else {
                    "github-write-review-ready"
                }),
            ),
            ("github-write-title", title.clone()),
            ("github-write-body", body(text)),
        ],
        MergePull {
            head_sha, method, ..
        } => vec![
            ("github-write-sha", head_sha.clone()),
            (
                "github-write-method",
                I18N.text(match method {
                    GithubMergeMethod::Merge => "github-write-merge",
                    GithubMergeMethod::Squash => "github-write-squash",
                    GithubMergeMethod::Rebase => "github-write-rebase",
                }),
            ),
        ],
        Api { request } => vec![(
            "github-write-request",
            serde_json::to_string_pretty(request).expect("GitHub API request is serializable"),
        )],
        Clone {
            destination,
            git_ref,
            pull,
        } => {
            let mut fields = vec![("github-write-destination", destination.clone())];
            if let Some(git_ref) = git_ref {
                fields.push(("github-write-ref", git_ref.clone()));
            }
            if let Some(pull) = pull {
                fields.push(("github-write-pr", format!("#{pull}")));
            }
            fields
        }
    }
}

#[tessera]
pub(crate) fn github_write_row(core: Actor, draft: GithubWriteDraft, changed: Callback) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let error = remember(|| false);
    let draft = Arc::new(draft);
    let repo = crate::connections::session(core)
        .github
        .filter(|route| route.repository == draft.repository);
    let account_api = matches!(&draft.operation, GithubWriteOperation::Api { .. });
    let login_required =
        (draft.slug.is_some() || account_api) && !crate::connections::github_signed_in();
    let can_send = !login_required
        && draft.status == GithubWriteStatus::Pending
        && (draft.slug.is_some() || account_api || repo.is_some());
    let pending = matches!(
        draft.status,
        GithubWriteStatus::Pending | GithubWriteStatus::Stale
    );
    let repository = draft.slug.clone().unwrap_or_else(|| {
        if account_api {
            return "api.github.com".to_owned();
        }
        repo.map_or_else(
            || {
                I18N.format(
                    "github-write-repository-id",
                    [("id", draft.repository.to_string().into())],
                )
            },
            |route| format!("{}/{}", route.owner, route.repo),
        )
    });
    let update = Callback::new({
        let draft = draft.clone();
        move || {
            error.set(!matches!(
                with_backend(|b| b.review_github_write(core, &draft, true)),
                Ok(true)
            ));
            changed.call();
        }
    });
    let dismiss = Callback::new({
        let draft = draft.clone();
        move || {
            error.set(!matches!(
                with_backend(|b| b.review_github_write(core, &draft, false)),
                Ok(true)
            ));
            changed.call();
        }
    });
    surface()
        .modifier(Modifier::new().fill_max_width())
        .shape(theme.shapes.large)
        .style(scheme.surface_container_low.into())
        .block_input(false)
        .child(move || {
            let draft = draft.clone();
            let repository = repository.clone();
            column()
                .modifier(Modifier::new().fill_max_width().padding_all(Dp(12.0)))
                .children(move || {
                    text(github_write_label(&draft.operation))
                        .style(theme.typography.title_small)
                        .color(scheme.on_surface);
                    text(repository.clone())
                        .style(theme.typography.body_medium)
                        .color(scheme.on_surface_variant);
                    if pending {
                        if let Some(workspace) = &draft.workspace {
                            text(I18N.text("github-write-workspace"))
                                .style(theme.typography.label_medium)
                                .color(scheme.on_surface_variant);
                            text(workspace.display().to_string())
                                .style(theme.typography.body_medium)
                                .color(scheme.on_surface);
                        }
                        for (label, value) in github_write_fields(&draft.operation) {
                            spacer().modifier(Modifier::new().height(Dp(8.0)));
                            text(I18N.text(label))
                                .style(theme.typography.label_medium)
                                .color(scheme.on_surface_variant);
                            // Exact text, not rendered Markdown, before an external write.
                            text(value)
                                .style(theme.typography.body_medium)
                                .color(scheme.on_surface);
                        }
                        if !can_send {
                            text(I18N.text(if login_required {
                                "github-write-login-required"
                            } else {
                                "github-write-stale"
                            }))
                            .style(theme.typography.body_medium)
                            .color(scheme.on_surface_variant);
                        }
                        row()
                            .cross_axis_alignment(CrossAxisAlignment::Center)
                            .children(move || {
                                button()
                                    .variant(ButtonVariant::Text)
                                    .on_click(move || dismiss.call())
                                    .child(|| text(I18N.text("github-write-reject")));
                                button()
                                    .variant(ButtonVariant::Tonal)
                                    .enabled(can_send)
                                    .on_click(move || update.call())
                                    .child(|| text(I18N.text("github-write-confirm")));
                            });
                    } else {
                        let status = I18N.text(match draft.status {
                            GithubWriteStatus::Rejected => "github-write-rejected",
                            GithubWriteStatus::Issued => "github-write-issuing",
                            GithubWriteStatus::NotSent => "github-write-not-sent",
                            GithubWriteStatus::Confirmed => "github-write-confirmed",
                            _ => "github-write-unknown",
                        });
                        let status = draft
                            .result
                            .as_ref()
                            .and_then(|r| r.number)
                            .map_or(status.clone(), |n| format!("{status} · #{n}"));
                        text(status)
                            .style(theme.typography.body_medium)
                            .color(scheme.on_surface_variant);
                        if let Some(path) = draft
                            .result
                            .as_ref()
                            .and_then(|result| result.checkout.clone())
                        {
                            text(path)
                                .style(theme.typography.body_medium)
                                .color(scheme.on_surface_variant);
                        }
                    }
                    if error.get() {
                        text(I18N.text("github-write-review-failed"))
                            .style(theme.typography.body_medium)
                            .color(scheme.error);
                    }
                });
        });
}

#[tessera]
fn activity_card(
    #[prop(into)] asset: tessera_ui::Asset,
    headline: String,
    body: String,
    actions: Option<tessera_ui::RenderSlot>,
    modifier: Option<Modifier>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    surface()
        .modifier(modifier.unwrap_or_default().fill_max_width())
        .shape(theme.shapes.large)
        .style(scheme.surface_container_low.into())
        .block_input(false)
        .child(move || {
            let (headline, body) = (headline.clone(), body.clone());
            row()
                .modifier(Modifier::new().fill_max_width().padding_all(Dp(12.0)))
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    icon()
                        .painter(asset.clone())
                        .size(Dp(20.0))
                        .tint(scheme.primary);
                    spacer().modifier(Modifier::new().width(Dp(12.0)));
                    let (headline, body) = (headline.clone(), body.clone());
                    column()
                        .modifier(Modifier::new().weight(1.0))
                        .children(move || {
                            text(headline.clone())
                                .style(theme.typography.label_large)
                                .color(scheme.on_surface);
                            if !body.is_empty() {
                                text(body.clone())
                                    .style(theme.typography.body_medium)
                                    .color(scheme.on_surface_variant);
                            }
                        });
                    if let Some(actions) = actions {
                        actions.render();
                    }
                });
        });
}

#[tessera]
pub(crate) fn notice_row(notice: Arc<ConversationNotice>) {
    let (asset, key) = match notice.kind {
        Notice::Progress => (outlined::INFO_SVG, "activity-notice-progress"),
        Notice::Ready => (outlined::TASK_ALT_SVG, "activity-notice-ready"),
        Notice::Decision => (outlined::HELP_SVG, "activity-notice-decision"),
        Notice::Blocked => (outlined::ERROR_SVG, "activity-notice-blocked"),
    };
    activity_card(asset, I18N.text(key), notice.text.clone());
}

#[tessera]
pub(crate) fn request_row(core: Actor, application: PermissionApplication, changed: Callback) {
    let PermissionResource::Path(path) = application.scope.resource.clone();
    let id = application.id;
    let review = move |approve: bool| {
        if with_backend(|b| b.review_worker_permission(core, id, approve)).is_ok() {
            changed.call();
        }
    };
    let headline = I18N.format("activity-request", [("path", path.into())]);
    activity_card(outlined::SHIELD_SVG, headline, application.reason.clone())
        .modifier(Modifier::new().semantics(SemanticsArgs {
            role: Some(Role::Alert),
            ..Default::default()
        }))
        .actions(move || {
            row()
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    button()
                        .variant(ButtonVariant::Text)
                        .accessibility_label(I18N.text("sandbox-deny"))
                        .on_click(move || review(false))
                        .child(|| text(I18N.text("sandbox-deny")));
                    button()
                        .variant(ButtonVariant::Tonal)
                        .accessibility_label(I18N.text("sandbox-approve"))
                        .on_click(move || review(true))
                        .child(|| text(I18N.text("sandbox-approve")));
                });
        });
}

#[tessera]
pub(crate) fn comment_row(core: Actor, draft: CommentDraft, changed: Callback) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let route = crate::connections::session(core).github;
    let pull = remember(String::new);
    let error = remember(|| None::<String>);
    let sending = remember(|| false);
    if sending.get()
        && let Some(route) = route.clone()
    {
        let draft = draft.clone();
        tessera_ui::launch_once(async move {
            let number = pull.get().trim().parse::<u64>().ok().filter(|n| *n > 0);
            let result = match number {
                None => Err(anyhow::anyhow!(I18N.text("comment-pull-help"))),
                Some(number) => {
                    let lookup = route.clone();
                    tessera_ui::on(tessera_ui::Dispatcher::Io, async move {
                        crate::connections::resolve_pull(&lookup, number)
                    })
                    .await
                    .and_then(|object| {
                        let target = crate::connections::comment_target(&route, number, object);
                        with_backend(|b| {
                            anyhow::ensure!(
                                b.approve_github_comment(core, draft.key, target, &draft.text)?,
                                "{}",
                                I18N.text("comment-stale")
                            );
                            b.start_github_comment(core, draft.key)?;
                            Ok(())
                        })
                    })
                }
            };
            sending.set(false);
            match result {
                Ok(()) => changed.call(),
                Err(e) => error.set(Some(format!("{e:#}"))),
            }
        });
    }
    let connected = route.is_some();
    let headline = I18N.text("comment-headline");
    activity_card(outlined::COMMENT_SVG, headline, draft.text.clone())
        .modifier(Modifier::new().semantics(SemanticsArgs {
            role: Some(Role::Alert),
            ..Default::default()
        }))
        .actions(move || {
            row()
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    tessera_components::md3::text_field::text_field()
                        .outlined()
                        .modifier(Modifier::new().width(Dp(120.0)))
                        .min_width(Dp::ZERO)
                        .label(I18N.text("comment-pull"))
                        .enabled(connected)
                        .on_change(move |v: String| {
                            pull.set(v.clone());
                            v
                        });
                    spacer().modifier(Modifier::new().width(Dp(8.0)));
                    button()
                        .variant(ButtonVariant::Tonal)
                        .enabled(connected && !sending.get())
                        .on_click(move || {
                            error.set(None);
                            sending.set(true);
                        })
                        .child(|| text(I18N.text("comment-approve")));
                });
        });
    if let Some(message) = error.get() {
        text(message)
            .style(theme.typography.body_small)
            .color(theme.color_scheme.error);
    } else if !connected {
        text(I18N.text("comment-no-repository"))
            .style(theme.typography.body_small)
            .color(theme.color_scheme.on_surface_variant);
    }
}

//! Workers of the open session: a status pill in the top bar that opens a side
//! sheet listing them, and a detail view for each.
use crate::{
    host::{conversation_updates, with_backend},
    res::I18N,
};
use dl_backend::{Actor, Outcome, Phase, Request, TraceStep};
use std::sync::Arc;
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment},
    boxed::boxed,
    column::column,
    md3::{
        button::{ButtonVariant, button},
        icon::icon,
        icon_button::icon_button,
        list_item::{ListItemColors, ListItemDefaults, ListItemVerticalAlignment, list_item},
        loading_indicator::loading_indicator,
        material_icons::{filled, outlined},
        modifier::ModifierExt as _,
        scrollable::ScrollableController,
        side_sheet::{SideSheetController, SideSheetPosition, modal_side_sheet},
        text::text,
        theme::MaterialTheme,
    },
    row::row,
    spacer::spacer,
};
use tessera_foundation::modifier::ModifierExt as _;
use tessera_ui::{Callback, Dp, Modifier, State, key, launch_once, remember, tessera, use_context};

#[derive(Clone, PartialEq)]
pub(crate) struct WorkerEntry {
    request: Request,
    worker: Actor,
    goal: String,
    phase: Phase,
    notes: Vec<String>,
    steps: Arc<Vec<TraceStep>>,
}

fn worker_entries(core: Actor) -> Vec<WorkerEntry> {
    let mut entries = with_backend(|b| {
        Ok(b.tasks(core)
            .into_iter()
            .filter(|(r, ..)| !r.children.is_empty())
            .map(|(request, job, _)| WorkerEntry {
                notes: b
                    .notes(&request)
                    .into_iter()
                    .map(|(action, _)| action)
                    .collect(),
                steps: Arc::new(crate::timeline::visible_steps(
                    &b.trace(&request).unwrap_or_default(),
                )),
                request,
                worker: job.actor,
                goal: job.body.text,
                phase: job.phase,
            })
            .collect::<Vec<_>>())
    })
    .unwrap_or_default();
    // TEMPORARY: demo Worker for review (crate::demo_trace).
    entries.push(WorkerEntry {
        request: Request::root(core, u64::MAX),
        worker: 0,
        goal: "Run the test suite and check the PR diff".into(),
        phase: Phase::Running,
        notes: vec!["Tests pass on Windows".into()],
        steps: Arc::new(crate::timeline::visible_steps(&crate::demo_trace::worker())),
    });
    // Live tasks first, then the rest in task order.
    entries.sort_by_key(|e| !e.phase.live());
    entries
}

fn phase_label(phase: &Phase) -> String {
    I18N.text(match phase {
        Phase::Queued | Phase::Resumable(_) => "activity-worker-queued",
        Phase::Running => "activity-worker-running",
        Phase::Waiting(reason) => match reason.as_str() {
            "child" | "team" => "activity-worker-waiting-workers",
            "device" | "device-profile" => "activity-worker-waiting-device",
            _ => "activity-worker-waiting",
        },
        Phase::Finished(Outcome::Success(_)) => "worker-succeeded",
        Phase::Finished(Outcome::Failure(_)) => "worker-failed",
        Phase::Cancelled => "worker-cancelled",
    })
}

async fn watch_worker_updates(
    revision: State<u64>,
    updates: Option<tokio::sync::watch::Receiver<crate::host::ConversationRevision>>,
) {
    let Some(mut updates) = updates else { return };
    while updates.changed().await.is_ok() {
        revision.with_mut(|n| *n = n.wrapping_add(1));
    }
}

/// Summary above the composer, hidden until the session has a Worker.
#[tessera]
pub(crate) fn workers_status(core: Actor, sheet: State<SideSheetController>) {
    let revision = remember(|| 0_u64);
    let updates = remember(|| conversation_updates().map(|(_, updates)| updates));
    launch_once(watch_worker_updates(revision, updates.get()));
    let _ = revision.get();
    let entries = worker_entries(core);
    if entries.is_empty() {
        return;
    }
    let live = entries.iter().filter(|e| e.phase.live()).count();
    let label = if live > 0 {
        I18N.format("workers-running", [("count", (live as i64).into())])
    } else {
        I18N.format("workers-count", [("count", (entries.len() as i64).into())])
    };
    // Apart from the composer: a gap below and an inset from its edge.
    boxed()
        .modifier(Modifier::new().padding_symmetric(Dp(4.0), Dp(8.0)))
        .children(move || {
            let label = label.clone();
            status_button(label, live > 0, sheet);
        });
}

#[tessera]
fn status_button(label: String, live: bool, sheet: State<SideSheetController>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    button()
        .variant(ButtonVariant::Tonal)
        .accessibility_label(label.clone())
        .on_click(move || sheet.with_mut(SideSheetController::open))
        .child(move || {
            let label = label.clone();
            row()
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    if live {
                        loading_indicator().modifier(Modifier::new().size(Dp(24.0), Dp(24.0)));
                    } else {
                        icon()
                            .painter(outlined::SMART_TOY_SVG)
                            .size(Dp(18.0))
                            .tint(theme.color_scheme.on_secondary_container);
                    }
                    spacer().modifier(Modifier::new().width(Dp(8.0)));
                    text(label.clone());
                });
        });
}

/// The side sheet: the session's Workers, or one Worker in detail.
#[tessera]
pub(crate) fn workers_sheet(
    core: Actor,
    sheet: State<SideSheetController>,
    detail: State<Option<crate::timeline::ToolDetail>>,
) {
    let selected = remember(|| None::<Request>);
    let revision = remember(|| 0_u64);
    let updates = remember(|| conversation_updates().map(|(_, updates)| updates));
    launch_once(watch_worker_updates(revision, updates.get()));
    let close = Callback::new(move || {
        sheet.with_mut(SideSheetController::close);
        selected.set(None);
    });
    modal_side_sheet(sheet)
        .position(SideSheetPosition::End)
        .max_width(Dp(420.0))
        .content_padding(Dp::ZERO)
        .accessibility_label(I18N.text("workers-title"))
        .on_close_request_shared(close)
        .side_sheet_content(move || {
            let _ = revision.get();
            let entries = worker_entries(core);
            let current = selected
                .get()
                .and_then(|r| entries.iter().find(|e| e.request == r).cloned());
            key(
                current.as_ref().map(|e| e.request.key),
                move || match current.clone() {
                    Some(entry) => {
                        worker_detail(entry, selected, detail);
                    }
                    None => {
                        worker_list(entries.clone(), selected, close);
                    }
                },
            );
        });
}

#[tessera]
fn sheet_header(title: String, leading: Callback, back: bool) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    row()
        .modifier(
            Modifier::new()
                .fill_max_width()
                .padding_symmetric(Dp(12.0), Dp(12.0)),
        )
        .cross_axis_alignment(CrossAxisAlignment::Center)
        .children(move || {
            icon_button()
                .standard()
                .icon(if back {
                    filled::ARROW_BACK_SVG
                } else {
                    filled::CLOSE_SVG
                })
                .accessibility_label(I18N.text(if back {
                    "workers-back"
                } else {
                    "workers-close"
                }))
                .on_click_shared(leading);
            spacer().modifier(Modifier::new().width(Dp(8.0)));
            text(title.clone())
                .single_line(true)
                .style(theme.typography.title_large)
                .color(theme.color_scheme.on_surface);
        });
}

#[tessera]
fn worker_list(entries: Vec<WorkerEntry>, selected: State<Option<Request>>, close: Callback) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scroll = remember(ScrollableController::new);
    column()
        .modifier(Modifier::new().fill_max_size())
        .children(move || {
            sheet_header(I18N.text("workers-title"), close, false);
            let entries = entries.clone();
            column()
                .modifier(
                    Modifier::new()
                        .weight(1.0)
                        .fill_max_width()
                        .vertical_scroll(scroll),
                )
                .children(move || {
                    if entries.is_empty() {
                        text(I18N.text("worker-none"))
                            .modifier(Modifier::new().padding_symmetric(Dp(24.0), Dp(8.0)))
                            .style(theme.typography.body_medium)
                            .color(theme.color_scheme.on_surface_variant);
                    }
                    for entry in entries.clone() {
                        worker_row(entry, selected);
                    }
                });
        });
}

#[tessera]
fn status_mark(phase: Phase) {
    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
    boxed()
        .modifier(Modifier::new().size(Dp(40.0), Dp(40.0)))
        .alignment(Alignment::Center)
        .children(move || {
            if phase.live() {
                loading_indicator()
                    .modifier(Modifier::new().size(Dp(32.0), Dp(32.0)))
                    .paused(matches!(phase, Phase::Queued | Phase::Resumable(_)));
            } else {
                let (asset, tint) = match &phase {
                    Phase::Finished(Outcome::Success(_)) => {
                        (outlined::CHECK_CIRCLE_SVG, scheme.primary)
                    }
                    Phase::Finished(Outcome::Failure(_)) => (outlined::ERROR_SVG, scheme.error),
                    _ => (outlined::STOP_CIRCLE_SVG, scheme.on_surface_variant),
                };
                icon().painter(asset).size(Dp(24.0)).tint(tint);
            }
        });
}

#[tessera]
fn worker_row(entry: WorkerEntry, selected: State<Option<Request>>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let calls = entry.steps.iter().filter(|s| s.call.is_some()).count();
    let mut supporting = phase_label(&entry.phase);
    if calls > 0 {
        supporting = I18N.format(
            "workers-row-calls",
            [
                ("state", supporting.into()),
                ("count", (calls as i64).into()),
            ],
        );
    }
    let request = entry.request.clone();
    let phase = entry.phase.clone();
    list_item()
        .modifier(Modifier::new().fill_max_width())
        .vertical_alignment(ListItemVerticalAlignment::Center)
        .colors(ListItemColors {
            container_color: tessera_ui::Color::TRANSPARENT,
            ..ListItemDefaults::colors(&theme.color_scheme)
        })
        .leading(move || status_mark(phase.clone()))
        .headline(entry.goal.clone())
        .supporting_text(supporting)
        .trailing(|| {
            icon().painter(filled::CHEVRON_RIGHT_SVG).size(Dp(20.0));
        })
        .on_click(move || selected.set(Some(request.clone())));
}

#[tessera]
fn worker_detail(
    entry: WorkerEntry,
    selected: State<Option<Request>>,
    detail: State<Option<crate::timeline::ToolDetail>>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let back = Callback::new(move || selected.set(None));
    let scroll = remember(ScrollableController::new);
    let error = remember(|| None::<String>);
    let confirming = remember(|| false);
    let live = entry.phase.live();
    let (core, worker) = (entry.request.core, entry.worker);
    let request = entry.request.clone();
    column()
        .modifier(Modifier::new().fill_max_size())
        .children(move || {
            sheet_header(I18N.text("workers-detail"), back, true);
            let entry = entry.clone();
            let request = request.clone();
            column()
                .modifier(
                    Modifier::new()
                        .weight(1.0)
                        .fill_max_width()
                        .vertical_scroll(scroll)
                        .padding_symmetric(Dp(24.0), Dp(4.0)),
                )
                .children(move || {
                    row()
                        .cross_axis_alignment(CrossAxisAlignment::Center)
                        .children({
                            let phase = entry.phase.clone();
                            move || {
                                status_mark(phase.clone());
                                spacer().modifier(Modifier::new().width(Dp(8.0)));
                                text(phase_label(&phase))
                                    .style(theme.typography.label_large)
                                    .color(scheme.on_surface_variant);
                            }
                        });
                    spacer().modifier(Modifier::new().height(Dp(8.0)));
                    text(entry.goal.clone())
                        .style(theme.typography.title_medium)
                        .color(scheme.on_surface);
                    match &entry.phase {
                        Phase::Finished(Outcome::Success(body)) if !body.text.is_empty() => {
                            spacer().modifier(Modifier::new().height(Dp(16.0)));
                            text(I18N.text("workers-result"))
                                .style(theme.typography.label_large)
                                .color(scheme.primary);
                            spacer().modifier(Modifier::new().height(Dp(4.0)));
                            text(body.text.clone())
                                .style(theme.typography.body_medium)
                                .color(scheme.on_surface);
                        }
                        Phase::Finished(Outcome::Failure(reason)) => {
                            spacer().modifier(Modifier::new().height(Dp(16.0)));
                            text(reason.clone())
                                .style(theme.typography.body_medium)
                                .color(scheme.error);
                        }
                        _ => {}
                    }
                    if !entry.steps.is_empty() {
                        spacer().modifier(Modifier::new().height(Dp(16.0)));
                        crate::timeline::timeline_card(entry.steps.clone(), detail);
                    }
                    for note in &entry.notes {
                        spacer().modifier(Modifier::new().height(Dp(8.0)));
                        text(I18N.format("worker-note", [("note", note.clone().into())]))
                            .style(theme.typography.body_small)
                            .color(scheme.on_surface_variant);
                    }
                    spacer().modifier(Modifier::new().height(Dp(16.0)));
                    let request = request.clone();
                    row()
                        .modifier(Modifier::new().fill_max_width())
                        .children(move || {
                            spacer().modifier(Modifier::new().weight(1.0));
                            let request = request.clone();
                            if live {
                                button()
                                    .variant(ButtonVariant::Text)
                                    .on_click(move || {
                                        if let Err(e) = with_backend(|b| b.cancel(request.clone()))
                                        {
                                            error.set(Some(format!("{e:#}")));
                                        }
                                    })
                                    .child(|| text(I18N.text("activity-worker-stop")));
                            }
                            if confirming.get() {
                                button()
                                    .variant(ButtonVariant::Text)
                                    .on_click(move || confirming.set(false))
                                    .child(|| text(I18N.text("worker-retire-cancel")));
                                button()
                                    .variant(ButtonVariant::Tonal)
                                    .on_click(move || {
                                        confirming.set(false);
                                        match with_backend(|b| b.delete_worker(core, worker)) {
                                            Ok(_) => selected.set(None),
                                            Err(e) => error.set(Some(format!("{e:#}"))),
                                        }
                                    })
                                    .child(|| text(I18N.text("worker-retire-confirm")));
                            } else {
                                button()
                                    .variant(ButtonVariant::Text)
                                    .on_click(move || confirming.set(true))
                                    .child(|| text(I18N.text("worker-retire")));
                            }
                        });
                    if let Some(message) = error.get() {
                        text(message)
                            .style(theme.typography.body_small)
                            .color(scheme.error);
                    }
                    spacer().modifier(Modifier::new().height(Dp(24.0)));
                });
        });
}

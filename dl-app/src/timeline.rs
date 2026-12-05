//! A request's step timeline: reasoning and tool calls, each internal tool
//! with its own summary, MCP tools rendered generically, and the raw JSON of
//! any call in a bottom sheet.
use crate::res::I18N;
use dl_backend::{TraceCall, TraceStep};
use serde_json::Value;
use std::sync::Arc;
use tessera_components::modifier::ModifierExt as _;
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment},
    boxed::boxed,
    column::column,
    md3::{
        bottom_sheet::{BottomSheetController, bottom_sheet},
        icon::icon,
        material_icons::{filled, outlined},
        surface::surface,
        text::text,
        theme::MaterialTheme,
    },
    row::row,
    spacer::spacer,
};
use tessera_foundation::modifier::{ClickableArgs, ModifierExt as _};
use tessera_ui::{Callback, Dp, Modifier, State, accesskit::Role, remember, tessera, use_context};

/// The call shown in the detail sheet.
#[derive(Clone, PartialEq)]
pub(crate) struct ToolDetail {
    title: String,
    arguments: String,
    result: Option<String>,
}

/// Steps worth showing: reasoning, or a call.
pub(crate) fn visible_steps(steps: &[TraceStep]) -> Vec<TraceStep> {
    let mut visible = Vec::new();
    for step in steps
        .iter()
        .filter(|s| !s.thinking.trim().is_empty() || s.call.is_some())
    {
        let mut step = step.clone();
        if step
            .call
            .as_ref()
            .is_some_and(|parent| parent.stages.iter().any(|stage| stage.alias != "bash"))
        {
            let mut stages = pipeline_rows(step.call.take().unwrap()).into_iter();
            step.call = stages.next();
            visible.push(step);
            for call in stages {
                visible.push(TraceStep {
                    thinking: String::new(),
                    thinking_ms: 0,
                    call: Some(call),
                });
            }
        } else {
            visible.push(step);
        }
    }
    visible
}

fn simple_shell(call: &TraceCall) -> bool {
    call.alias == "bash"
        && !call.error
        && call
            .result
            .as_ref()
            .is_some_and(|r| *r == serde_json::json!({"exit_code":0}))
}

fn pipeline_rows(mut parent: TraceCall) -> Vec<TraceCall> {
    let mut rows: Vec<TraceCall> = Vec::new();
    let mut stages = std::mem::take(&mut parent.stages).into_iter().peekable();
    while let Some(mut stage) = stages.next() {
        if simple_shell(&stage) && stages.peek().is_some_and(simple_shell) {
            let mut commands = vec![text_arg(&stage.arguments, "cmd")];
            while stages.peek().is_some_and(simple_shell) {
                commands.push(text_arg(&stages.next().unwrap().arguments, "cmd"));
            }
            stage.arguments["cmd"] = Value::String(commands.join("\n"));
        }
        rows.push(stage);
    }
    // The shell's aggregate stdout/stderr belongs in details, not in a second
    // wrapping row, and must not change the last stage's own status.
    if let Some(last) = rows.last_mut()
        && let (Some(stage), Some(shell)) = (last.result.as_mut(), parent.result)
    {
        *stage = serde_json::json!({"stage": stage, "bash": shell});
    }
    rows
}

fn seconds(ms: u64) -> String {
    format!("{:.1}", ms as f64 / 1000.0)
}

fn duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{}s", seconds(ms))
    }
}

fn text_arg(arguments: &Value, key: &str) -> String {
    arguments[key].as_str().unwrap_or_default().to_owned()
}

/// Icon, title and one-line detail for a call. Internal tools are adapted one
/// by one; MCP tools share a generic form.
fn summary(call: &TraceCall) -> (tessera_ui::Asset, String, String) {
    let args = &call.arguments;
    match call.alias.as_str() {
        "bash" => (
            outlined::TERMINAL_SVG,
            I18N.text("tool-exec"),
            text_arg(args, "cmd"),
        ),
        "write_stdin" => {
            let chars = text_arg(args, "chars");
            if chars.is_empty() {
                (
                    outlined::TERMINAL_SVG,
                    I18N.text("tool-poll"),
                    text_arg(args, "session_id"),
                )
            } else {
                (outlined::KEYBOARD_SVG, I18N.text("tool-stdin"), chars)
            }
        }
        "request_write_access" => (
            outlined::SHIELD_SVG,
            I18N.text(if args["operation"].as_str() == Some("read") {
                "tool-permission-read"
            } else {
                "tool-permission-write"
            }),
            text_arg(args, "path"),
        ),
        "save_note" => (
            outlined::EDIT_NOTE_SVG,
            I18N.text("tool-note"),
            text_arg(args, "text"),
        ),
        "delegate" => (
            outlined::SMART_TOY_SVG,
            I18N.text("tool-delegate"),
            text_arg(args, "goal"),
        ),
        "delegate_parallel" | "create_team" => {
            let goals: Vec<&str> = args["goals"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|g| g.as_str().or_else(|| g["goal"].as_str()))
                .collect();
            (
                outlined::GROUPS_SVG,
                I18N.format(
                    if call.alias == "create_team" {
                        "tool-team"
                    } else {
                        "tool-delegate-many"
                    },
                    [("count", (goals.len() as i64).into())],
                ),
                goals.join(" · "),
            )
        }
        "read_thread_message" => (
            outlined::FORUM_SVG,
            I18N.text("tool-read-message"),
            format!("#{}", args["message_id"]),
        ),
        "route_workers" => {
            let goals: Vec<&str> = args["goals"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            (
                outlined::CALL_SPLIT_SVG,
                I18N.format("tool-route", [("count", (goals.len() as i64).into())]),
                goals.join(" · "),
            )
        }
        "read_link" => {
            let link = &args["link"];
            let (key, target) = if let Some(id) = link.get("thread") {
                ("tool-link-thread", format!("#{id}"))
            } else if let Some(id) = link.get("message") {
                ("tool-link-message", format!("#{id}"))
            } else if let Some(id) = link.get("worker") {
                ("tool-link-worker", format!("#{id}"))
            } else if let Some(task) = link.get("task") {
                let mut path = vec![task["core"].to_string(), task["key"].to_string()];
                path.extend(
                    task["children"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(Value::to_string),
                );
                ("tool-link-task", path.join("/"))
            } else {
                ("tool-link-other", compact(link))
            };
            (outlined::LINK_SVG, I18N.text(key), target)
        }
        "github_read" | "github_api_read" | "github_search" | "github_write_draft"
            if call
                .result
                .as_ref()
                .and_then(|result| result["code"].as_str())
                == Some("github_login_required") =>
        {
            (
                outlined::CODE_SVG,
                I18N.text("github-sign-in"),
                String::new(),
            )
        }
        "github_read" => {
            let number = args.get("number").or_else(|| args.get("pull"));
            let number = || number.map(Value::to_string).unwrap_or_default().into();
            let (title, mut detail) = match args["operation"].as_str() {
                Some("issue") => (
                    I18N.format("tool-github-issue", [("number", number())]),
                    String::new(),
                ),
                Some("issues") => (I18N.text("tool-github-issues"), String::new()),
                Some("pulls") => (I18N.text("tool-github-pulls"), String::new()),
                Some("branches") => (I18N.text("tool-github-branches"), String::new()),
                Some("contents") => (
                    I18N.text("tool-github-contents"),
                    args["path"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("/")
                        .to_owned(),
                ),
                Some("issue_comments") => (
                    I18N.format("tool-github-issue-comments", [("number", number())]),
                    String::new(),
                ),
                Some("repository") => (I18N.text("tool-github-repository"), String::new()),
                op => (
                    I18N.format("tool-github", [("pull", number())]),
                    I18N.text(match op {
                        Some("diff") => "tool-github-diff",
                        Some("reviews") => "tool-github-reviews",
                        Some("checks") => "tool-github-checks",
                        Some("pull_comments") => "tool-github-comments",
                        Some("files") => "tool-github-files",
                        _ => "tool-github-pull",
                    }),
                ),
            };
            if let Some(page) = args["page"].as_i64().filter(|page| *page > 1) {
                if !detail.is_empty() {
                    detail.push_str(" · ");
                }
                detail.push_str(&I18N.format("tool-github-page", [("page", page.into())]));
            }
            (outlined::CODE_SVG, title, detail)
        }
        "github_api_read" => (
            outlined::CODE_SVG,
            I18N.text("tool-github-api-read"),
            text_arg(args, "endpoint"),
        ),
        "github_search" => (
            outlined::CODE_SVG,
            I18N.text("tool-github-search"),
            text_arg(args, "query"),
        ),
        "github_write_draft" => (
            outlined::CODE_SVG,
            I18N.text("tool-github-write-draft"),
            args["number"]
                .as_u64()
                .map(|n| format!("#{n}"))
                .unwrap_or_default(),
        ),
        "run_device_profile" => (
            outlined::DEVICES_SVG,
            I18N.text("tool-device"),
            String::new(),
        ),
        alias if alias.starts_with("mcp__") => (
            outlined::EXTENSION_SVG,
            I18N.format(
                "tool-mcp",
                [(
                    "name",
                    call.tool.clone().unwrap_or_else(|| alias.into()).into(),
                )],
            ),
            compact(args),
        ),
        alias => (
            outlined::BUILD_SVG,
            I18N.format("tool-generic", [("name", alias.to_owned().into())]),
            compact(args),
        ),
    }
}

/// Arguments on one line, for MCP and unknown tools.
fn compact(arguments: &Value) -> String {
    match arguments {
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| match v {
                Value::String(s) => format!("{k}: {s}"),
                other => format!("{k}: {other}"),
            })
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    }
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// The recorded steps of one request, collapsed to a single summary line
/// until opened.
#[tessera]
pub(crate) fn timeline_card(steps: Arc<Vec<TraceStep>>, detail: State<Option<ToolDetail>>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let open = remember(|| false);
    let thought: u64 = steps.iter().map(|s| s.thinking_ms).sum();
    let calls = steps.iter().filter(|s| s.call.is_some()).count();
    let headline = if open.get() {
        I18N.text("timeline-collapse")
    } else if calls == 0 {
        I18N.format("timeline-thought", [("seconds", seconds(thought).into())])
    } else {
        I18N.format(
            "timeline-summary",
            [
                ("seconds", seconds(thought).into()),
                ("count", (calls as i64).into()),
            ],
        )
    };
    surface()
        .modifier(Modifier::new().fill_max_width())
        .shape(theme.shapes.large)
        .style(scheme.surface_container.into())
        .child(move || {
            let steps = steps.clone();
            let headline = headline.clone();
            column()
                .modifier(
                    Modifier::new()
                        .fill_max_width()
                        .padding_symmetric(Dp(8.0), Dp(4.0)),
                )
                .children(move || {
                    header_row(headline.clone(), open.get())
                        .on_click(move || open.with_mut(|o| *o = !*o));
                    let steps = steps.clone();
                    expandable(open.get(), move || {
                        let steps = steps.clone();
                        column()
                            .modifier(Modifier::new().fill_max_width())
                            .children(move || {
                                let last = steps.len().saturating_sub(1);
                                for (index, step) in steps.iter().enumerate() {
                                    let step = step.clone();
                                    if !step.thinking.trim().is_empty() {
                                        thinking_row(step.thinking.clone(), step.thinking_ms)
                                            .connected(step.call.is_some() || index < last);
                                    }
                                    if let Some(call) = step.call {
                                        tool_row(call, detail).connected(index < last);
                                    }
                                }
                            });
                    });
                });
        });
}

#[tessera]
fn header_row(label: String, open: bool, on_click: Option<Callback>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let modifier = Modifier::new().fill_max_width().clickable(ClickableArgs {
        on_click: on_click.unwrap_or_else(Callback::noop),
        role: Some(Role::Button),
        label: Some(label.clone()),
        ..Default::default()
    });
    row()
        .modifier(modifier.padding_symmetric(Dp(8.0), Dp(10.0)))
        .cross_axis_alignment(CrossAxisAlignment::Center)
        .children(move || {
            glyph(
                if open {
                    filled::EXPAND_LESS_SVG
                } else {
                    filled::EXPAND_MORE_SVG
                },
                scheme.primary,
            );
            spacer().modifier(Modifier::new().width(Dp(12.0)));
            text(label.clone())
                .style(theme.typography.label_large)
                .color(if open {
                    scheme.primary
                } else {
                    scheme.on_surface_variant
                });
        });
}

/// Width of the icon column; every row's icon and title line up on it.
const RAIL: Dp = Dp(24.0);

/// An icon centered in a square the height of a title line.
#[tessera]
fn glyph(#[prop(into)] asset: tessera_ui::Asset, tint: tessera_ui::Color) {
    boxed()
        .modifier(Modifier::new().size(RAIL, RAIL))
        .alignment(Alignment::Center)
        .children(move || {
            icon().painter(asset.clone()).size(Dp(20.0)).tint(tint);
        });
}

/// Leading icon with the connector line to the next step.
#[tessera]
fn rail(#[prop(into)] asset: tessera_ui::Asset, connected: bool) {
    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
    column()
        .modifier(Modifier::new().width(RAIL).fill_max_height())
        .cross_axis_alignment(CrossAxisAlignment::Center)
        .children(move || {
            glyph(asset.clone(), scheme.on_surface_variant);
            if connected {
                spacer().modifier(Modifier::new().height(Dp(4.0)));
                boxed()
                    .modifier(
                        Modifier::new()
                            .width(Dp(1.0))
                            .weight(1.0)
                            .background(scheme.outline_variant),
                    )
                    .children(|| {});
            }
        });
}

#[tessera]
fn thinking_row(thinking: String, ms: u64, connected: Option<bool>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let open = remember(|| false);
    let label = I18N.format("timeline-thought", [("seconds", seconds(ms).into())]);
    row()
        .modifier(
            Modifier::new()
                .fill_max_width()
                .padding_symmetric(Dp(8.0), Dp(6.0)),
        )
        .children(move || {
            rail(outlined::LIGHTBULB_SVG, connected.unwrap_or(false));
            spacer().modifier(Modifier::new().width(Dp(12.0)));
            let thinking = thinking.clone();
            let label = label.clone();
            column()
                .modifier(Modifier::new().weight(1.0))
                .children(move || {
                    let toggle = Callback::new(move || open.with_mut(|o| *o = !*o));
                    row()
                        .modifier(Modifier::new().fill_max_width().clickable(ClickableArgs {
                            on_click: toggle,
                            role: Some(Role::Button),
                            label: Some(label.clone()),
                            ..Default::default()
                        }))
                        .cross_axis_alignment(CrossAxisAlignment::Center)
                        .children({
                            let label = label.clone();
                            move || {
                                text(label.clone())
                                    .modifier(
                                        Modifier::new()
                                            .weight(1.0)
                                            .padding_symmetric(Dp::ZERO, Dp(2.0)),
                                    )
                                    .style(theme.typography.body_medium)
                                    .color(scheme.on_surface_variant);
                                icon()
                                    .painter(if open.get() {
                                        filled::EXPAND_LESS_SVG
                                    } else {
                                        filled::EXPAND_MORE_SVG
                                    })
                                    .size(Dp(20.0))
                                    .tint(scheme.on_surface_variant);
                            }
                        });
                    let thinking = thinking.clone();
                    expandable(open.get(), move || {
                        text(thinking.trim().to_owned())
                            .modifier(Modifier::new().padding_symmetric(Dp::ZERO, Dp(4.0)))
                            .style(theme.typography.body_small)
                            .color(scheme.on_surface_variant);
                    });
                });
        });
}

#[tessera]
fn tool_row(call: TraceCall, detail: State<Option<ToolDetail>>, connected: Option<bool>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let (asset, title, line) = summary(&call);
    let pending = call.result.is_none();
    let failed = call.error;
    let status = if pending {
        I18N.text("timeline-running")
    } else if failed {
        I18N.text("timeline-failed")
    } else {
        String::new()
    };
    let label = if status.is_empty() {
        title.clone()
    } else {
        format!("{title} — {status}")
    };
    let sheet = ToolDetail {
        title: title.clone(),
        arguments: pretty(&call.arguments),
        result: call.result.as_ref().map(pretty),
    };
    let show = Callback::new(move || detail.set(Some(sheet.clone())));
    row()
        .modifier(
            Modifier::new()
                .fill_max_width()
                .clickable(ClickableArgs {
                    on_click: show,
                    role: Some(Role::Button),
                    label: Some(label),
                    ..Default::default()
                })
                .padding_symmetric(Dp(8.0), Dp(6.0)),
        )
        .cross_axis_alignment(CrossAxisAlignment::Stretch)
        .children(move || {
            rail(asset.clone(), connected.unwrap_or(false));
            spacer().modifier(Modifier::new().width(Dp(12.0)));
            let (title, line) = (title.clone(), line.clone());
            column()
                .modifier(Modifier::new().weight(1.0))
                .children(move || {
                    text(title.clone())
                        .modifier(Modifier::new().padding_symmetric(Dp::ZERO, Dp(2.0)))
                        .style(theme.typography.body_medium)
                        .color(if failed {
                            scheme.error
                        } else {
                            scheme.on_surface
                        });
                    if !line.is_empty() {
                        text(line.lines().next().unwrap_or_default().to_owned())
                            .single_line(true)
                            .style(theme.typography.body_small)
                            .color(scheme.on_surface_variant);
                    }
                });
            let trailing = if status.is_empty() {
                call.duration_ms.map(duration).unwrap_or_default()
            } else {
                status.clone()
            };
            row()
                .modifier(Modifier::new().height(RAIL))
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    if !trailing.is_empty() {
                        text(trailing.clone())
                            .style(theme.typography.label_medium)
                            .color(scheme.on_surface_variant);
                        spacer().modifier(Modifier::new().width(Dp(8.0)));
                    }
                    glyph(filled::CHEVRON_RIGHT_SVG, scheme.on_surface_variant);
                });
        });
}

/// Reasoning arriving now: a card that shows only the top lines until opened.
#[tessera]
pub(crate) fn live_thinking(thinking: String) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let open = remember(|| false);
    surface()
        .modifier(Modifier::new().fill_max_width())
        .shape(theme.shapes.large)
        .style(scheme.surface_container.into())
        .child(move || {
            let thinking = thinking.clone();
            column()
                .modifier(
                    Modifier::new()
                        .fill_max_width()
                        .padding_symmetric(Dp(8.0), Dp(4.0)),
                )
                .children(move || {
                    header_row(I18N.text("timeline-thinking"), open.get())
                        .on_click(move || open.with_mut(|o| *o = !*o));
                    // The top three lines always show; the rest unfold.
                    let trimmed = thinking.trim();
                    let mut lines = trimmed.lines();
                    let top: Vec<&str> = lines.by_ref().take(3).collect();
                    let rest = lines.collect::<Vec<_>>().join("\n");
                    text(top.join("\n"))
                        .modifier(Modifier::new().padding_symmetric(Dp(40.0), Dp(4.0)))
                        .style(theme.typography.body_small)
                        .color(scheme.on_surface_variant);
                    if !rest.is_empty() {
                        expandable(open.get(), move || {
                            text(rest.clone())
                                .modifier(Modifier::new().padding_symmetric(Dp(40.0), Dp(0.0)))
                                .style(theme.typography.body_small)
                                .color(scheme.on_surface_variant);
                        });
                    }
                });
        });
}

/// Raw JSON of a call, opened from a tool row.
#[tessera]
pub(crate) fn tool_sheet(detail: State<Option<ToolDetail>>) {
    let controller = remember(|| BottomSheetController::new(false));
    let current = detail.get();
    let open = controller.with(BottomSheetController::is_open);
    if current.is_some() && !open {
        controller.with_mut(BottomSheetController::open);
    }
    let close = Callback::new(move || {
        controller.with_mut(BottomSheetController::close);
        detail.set(None);
    });
    bottom_sheet(controller)
        .accessibility_label(I18N.text("tool-detail"))
        .on_close_request_shared(close)
        .bottom_sheet_content(move || {
            let theme = use_context::<MaterialTheme>().unwrap().get();
            let Some(detail) = current.clone() else {
                return;
            };
            column()
                .modifier(
                    Modifier::new()
                        .fill_max_width()
                        .padding_symmetric(Dp(24.0), Dp(8.0)),
                )
                .children(move || {
                    text(I18N.text("tool-detail"))
                        .style(theme.typography.headline_small)
                        .color(theme.color_scheme.on_surface);
                    spacer().modifier(Modifier::new().height(Dp(12.0)));
                    text(detail.title.clone())
                        .style(theme.typography.title_medium)
                        .color(theme.color_scheme.on_surface);
                    spacer().modifier(Modifier::new().height(Dp(8.0)));
                    json_block(detail.arguments.clone());
                    spacer().modifier(Modifier::new().height(Dp(12.0)));
                    text(I18N.text("tool-result"))
                        .style(theme.typography.title_medium)
                        .color(theme.color_scheme.on_surface);
                    spacer().modifier(Modifier::new().height(Dp(8.0)));
                    match &detail.result {
                        Some(result) => {
                            json_block(result.clone());
                        }
                        None => {
                            boxed().alignment(Alignment::CenterStart).children(move || {
                                text(I18N.text("tool-no-result"))
                                    .style(theme.typography.body_medium)
                                    .color(theme.color_scheme.on_surface_variant);
                            });
                        }
                    }
                    spacer().modifier(Modifier::new().height(Dp(24.0)));
                });
        });
}

/// Pretty JSON as a highlighted code block with a copy button.
#[tessera]
fn json_block(json: String) {
    let source: std::sync::Arc<str> = format!("```json\n{json}\n```").into();
    tessera_markdown::markdown(source)
        .wrap_code_blocks(true)
        .code_block_copy(tessera_markdown::CodeBlockCopy {
            label: I18N.text("message-copy-code"),
            on_copy: tessera_ui::CallbackWith::new(|code: std::sync::Arc<str>| {
                tessera_platform::clipboard::set_text(&code)
            }),
        });
}

/// Measures its content at natural height and reports a fraction of it, so a
/// clipped parent can grow or shrink smoothly.
#[derive(Clone, PartialEq)]
struct Reveal {
    fraction: f32,
}

impl tessera_ui::LayoutPolicy for Reveal {
    fn measure(
        &self,
        scope: &mut tessera_ui::layout::MeasureScope<'_>,
    ) -> Result<tessera_ui::LayoutResult, tessera_ui::MeasurementError> {
        let parent = scope.parent_constraint();
        let constraint = tessera_ui::Constraint {
            width: parent.width(),
            height: tessera_ui::AxisConstraint::new(tessera_ui::Px::ZERO, None),
        };
        let mut result = tessera_ui::LayoutResult::new(tessera_ui::ComputedData::ZERO);
        for child in scope.children() {
            let size = child.measure(scope, &constraint)?.size();
            result.size = tessera_ui::ComputedData {
                width: size.width,
                height: tessera_ui::Px((size.height.0 as f32 * self.fraction).round() as i32),
            };
            result.place_child(child, tessera_ui::PxPosition::ZERO);
        }
        Ok(result)
    }
}

/// Expands and collapses its content with an emphasized-decelerate height
/// and opacity transition. Collapsed content is not composed.
#[tessera]
fn expandable(open: bool, content: tessera_ui::RenderSlot) {
    let progress = remember(|| if open { 1.0_f32 } else { 0.0 });
    let target = if open { 1.0 } else { 0.0 };
    tessera_ui::launch(open, async move {
        const DURATION: f32 = 0.25;
        let from = progress.get();
        if from == target {
            return;
        }
        let start = tessera_ui::with_frame_time(|now| now).await;
        loop {
            let done = tessera_ui::with_frame_time(|now| {
                let t = (now.saturating_duration_since(start).as_secs_f32() / DURATION).min(1.0);
                let eased = 1.0 - (1.0 - t).powi(3);
                progress.set(from + (target - from) * eased);
                t >= 1.0
            })
            .await;
            if done {
                break;
            }
        }
    });
    let fraction = progress.get();
    if fraction <= 0.0 {
        return;
    }
    let mut modifier = Modifier::new().fill_max_width().clip_to_bounds();
    if fraction < 1.0 {
        modifier = modifier.alpha(fraction);
    }
    boxed().modifier(modifier).children(move || {
        tessera_ui::layout::layout(Reveal { fraction }).child(move || content.render());
    });
}

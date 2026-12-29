//! A request's step timeline: reasoning and tool calls, each internal tool
//! with its own summary, MCP tools rendered generically, and the raw JSON of
//! any call in a bottom sheet.
use crate::{app::bottom_sheet_content, res::I18N};
use dl_backend::{Actor, TerminalOutputPage, TerminalStatus, TraceCall, TraceStep};
use serde_json::Value;
use std::sync::Arc;
use tessera_components::modifier::ModifierExt as _;
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment},
    boxed::boxed,
    column::column,
    md3::{
        bottom_sheet::{BottomSheetController, bottom_sheet},
        button::{ButtonVariant, button},
        icon::icon,
        material_icons::{filled, outlined},
        modifier::ModifierExt as _,
        scrollable::ScrollableController,
        surface::surface,
        text::{TextContent, text},
        theme::MaterialTheme,
    },
    row::row,
    spacer::spacer,
};
use tessera_foundation::modifier::{ClickableArgs, ModifierExt as _};
use tessera_ui::{
    Callback, CallbackWith, Dp, Modifier, State, accesskit::Role, remember, remember_with_key,
    tessera, use_context,
};

/// The call shown in the detail sheet.
#[derive(Clone, PartialEq)]
pub(crate) struct ToolDetail {
    title: String,
    arguments: String,
    result: Option<String>,
    output_id: Option<String>,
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
                    started_ms: 0,
                    ended_ms: 0,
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
        && let Some(shell) = parent.result
    {
        let stage = last.result.take();
        last.result = Some(serde_json::json!({"stage": stage, "bash": shell}));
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

fn task_args(arguments: &Value) -> &[Value] {
    arguments
        .get("goal")
        .or_else(|| arguments.get("goals"))
        .map_or(&[], |value| match value {
            Value::Array(tasks) => tasks.as_slice(),
            Value::String(_) | Value::Object(_) => std::slice::from_ref(value),
            _ => &[],
        })
}

fn without_execution(call: &TraceCall) -> bool {
    call.result
        .as_ref()
        .is_some_and(|result| result["executed"] == false)
}

/// Icon, title and one-line detail for a call. Internal tools are adapted one
/// by one; MCP tools share a generic form.
fn summary(call: &TraceCall) -> (tessera_ui::Asset, String, String) {
    let args = &call.arguments;
    match call.alias.as_str() {
        "bash" => (
            outlined::TERMINAL_SVG,
            I18N.text(if without_execution(call) {
                "tool-exec-blocked"
            } else {
                "tool-exec"
            }),
            text_arg(args, "cmd"),
        ),
        "browser" => {
            let action = text_arg(args, "action");
            let url = text_arg(args, "url");
            let detail = if !url.is_empty() {
                if action.is_empty() {
                    url
                } else {
                    format!("{action}: {url}")
                }
            } else if !action.is_empty() {
                action
            } else {
                compact(args)
            };
            (outlined::LANGUAGE_SVG, I18N.text("tool-browser"), detail)
        }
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
        "delegate" | "delegate_parallel" | "route_workers" => {
            let tasks = task_args(args);
            let mut titles = tasks
                .iter()
                .filter_map(|task| task["title"].as_str())
                .collect::<Vec<_>>()
                .join(" · ");
            if tasks.len() == 1 && titles.is_empty() {
                titles = text_arg(args, "title");
            }
            let (icon, label) = if call.alias == "route_workers" {
                (outlined::CALL_SPLIT_SVG, "tool-route")
            } else if tasks.len() <= 1 {
                (outlined::SMART_TOY_SVG, "tool-delegate")
            } else {
                (outlined::GROUPS_SVG, "tool-delegate-many")
            };
            (
                icon,
                if without_execution(call) {
                    I18N.text("tool-dispatch-rejected")
                } else if label == "tool-delegate" {
                    I18N.text(label)
                } else {
                    I18N.format(label, [("count", (tasks.len() as i64).into())])
                },
                titles,
            )
        }
        "create_team" => {
            let goals: Vec<_> = task_args(args).iter().filter_map(Value::as_str).collect();
            (
                outlined::GROUPS_SVG,
                if without_execution(call) {
                    I18N.text("tool-dispatch-rejected")
                } else {
                    I18N.format("tool-team", [("count", (goals.len() as i64).into())])
                },
                goals.join(" · "),
            )
        }
        "thread" => {
            let label = match args["action"].as_str() {
                Some("list") => "tool-channel-list",
                Some("create") => "tool-channel-create",
                Some("subscribe") => "tool-channel-subscribe",
                Some("unsubscribe") => "tool-channel-unsubscribe",
                Some("post") => "tool-channel-post",
                Some("read") => "tool-channel-read",
                _ => "tool-channel",
            };
            let detail = args["channel_id"]
                .as_u64()
                .map_or_else(|| text_arg(args, "name"), |id| format!("#{id}"));
            (outlined::FORUM_SVG, I18N.text(label), detail)
        }
        "read_thread_message" => (
            outlined::FORUM_SVG,
            I18N.text("tool-read-message"),
            format!("#{}", args["message_id"]),
        ),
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
        "github_read" | "github_api_read" | "github_search" | "github_write" | "github_clone"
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
        "github_write" => (
            outlined::CODE_SVG,
            I18N.text("tool-github-write"),
            args["number"]
                .as_u64()
                .map(|n| format!("#{n}"))
                .unwrap_or_default(),
        ),
        "github_clone" => (
            outlined::CODE_SVG,
            I18N.text("tool-github-clone"),
            text_arg(args, "destination"),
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

fn terminal_status(result: &Value) -> Option<String> {
    if result["status"] == "unknown" {
        return Some(I18N.text("timeline-result-unknown"));
    }
    // A native receipt wraps the observation in Outcome::Success; a shell
    // stage records its exit code directly.
    let decoded = result["Success"]["text"]
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    let observation = decoded.as_ref().unwrap_or(result);
    if let Some(code) = observation["exit_code"].as_i64().filter(|&code| code != 0) {
        Some(I18N.format("timeline-exit-code", [("code", code.to_string().into())]))
    } else {
        observation["signal"].as_i64().map(|signal| {
            I18N.format(
                "timeline-exit-signal",
                [("signal", signal.to_string().into())],
            )
        })
    }
}

fn tool_status(call: &TraceCall) -> (bool, String) {
    let Some(result) = call.result.as_ref() else {
        return (false, I18N.text("timeline-running"));
    };
    let stage = result.get("stage").filter(|_| call.call_id.is_none());
    let own = stage.unwrap_or(result);
    let terminal = matches!(call.alias.as_str(), "bash" | "write_stdin");
    let unknown = terminal && own["status"] == "unknown";
    let failed = call.error && !unknown;
    let mut status = if failed {
        I18N.text("timeline-failed")
    } else if terminal {
        terminal_status(own).unwrap_or_default()
    } else {
        String::new()
    };
    // Flattened pipelines keep the stages' own statuses. Report a noteworthy
    // aggregate outcome separately on the last row, without marking it failed.
    if let Some(shell) = stage.and_then(|_| result.get("bash"))
        && let Some(aggregate) = if shell.get("Failure").is_some() {
            Some(I18N.text("timeline-failed"))
        } else {
            terminal_status(shell)
        }
    {
        let label = I18N.format("timeline-shell-status", [("status", aggregate.into())]);
        if !status.is_empty() {
            status.push_str(" · ");
        }
        status.push_str(&label);
    }
    (failed, status)
}

#[tessera]
fn tool_row(call: TraceCall, detail: State<Option<ToolDetail>>, connected: Option<bool>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let (asset, title, line) = summary(&call);
    let (failed, status) = tool_status(&call);
    let label = if status.is_empty() {
        title.clone()
    } else {
        format!("{title} — {status}")
    };
    let sheet = ToolDetail {
        title: title.clone(),
        arguments: pretty(&call.arguments),
        result: call.result.as_ref().map(pretty),
        output_id: call.result.as_ref().and_then(|value| {
            let observation = if let Some(bash) = value.get("bash") {
                bash
            } else if matches!(call.alias.as_str(), "bash" | "write_stdin") {
                value
            } else {
                return None;
            };
            observation["output_id"].as_str().map(str::to_owned)
        }),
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

/// Reasoning arriving now: follow the newest wrapped lines until opened.
#[tessera]
pub(crate) fn live_thinking(thinking: String) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let open = remember(|| false);
    let style = theme.typography.body_small;
    let line_height = style.line_height.unwrap_or(Dp(style.font_size.0 * 1.2));
    let thinking = TextContent::from(thinking.trim());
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
                    let expanded = open.get();
                    header_row(I18N.text("timeline-thinking"), expanded)
                        .on_click(move || open.with_mut(|o| *o = !*o));
                    let thinking = thinking.clone();
                    boxed()
                        .modifier(Modifier::new().padding_symmetric(Dp(40.0), Dp(4.0)))
                        .children(move || {
                            let thinking = thinking.clone();
                            expandable(expanded, move || {
                                text(thinking.clone())
                                    .style(style)
                                    .color(scheme.on_surface_variant);
                            })
                            .bottom_preview(Dp(line_height.0 * 3.0));
                        });
                });
        });
}

/// Raw JSON of a call, opened from a tool row.
#[tessera]
pub(crate) fn tool_sheet(core: Actor, detail: State<Option<ToolDetail>>) {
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
            let scroll = remember(ScrollableController::new);
            column()
                .modifier(
                    // The viewport gets the safe height left below the sheet handle.
                    bottom_sheet_content(Modifier::new().weight(1.0).fill_max_width())
                        .vertical_scroll(scroll)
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
                    if let Some(id) = &detail.output_id {
                        terminal_pages(core, id.clone());
                    }
                    spacer().modifier(Modifier::new().height(Dp(24.0)));
                });
        });
}

#[derive(Clone, Default)]
struct OutputViewer {
    page: Option<Arc<TerminalOutputPage>>,
    previous: Vec<u64>,
    failed: bool,
}

#[tessera]
fn terminal_pages(core: Actor, id: String) {
    let state = remember_with_key((core, id.clone()), OutputViewer::default);
    let current = state.get();
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let read =
        CallbackWith::new(
            move |(cursor, previous): (u64, Vec<u64>)| match crate::host::with_backend(|backend| {
                backend.read_terminal_output(core, &id, cursor)
            }) {
                Ok(page) => state.set(OutputViewer {
                    page: Some(Arc::new(page)),
                    previous,
                    failed: false,
                }),
                Err(_) => state.with_mut(|s| s.failed = true),
            },
        );
    if let Some(page) = current.page {
        spacer().modifier(Modifier::new().height(Dp(12.0)));
        text(I18N.text("terminal-output"))
            .style(theme.typography.title_medium)
            .color(theme.color_scheme.on_surface);
        if page.output_incomplete {
            text(I18N.text("terminal-output-incomplete"))
                .style(theme.typography.body_medium)
                .color(theme.color_scheme.on_surface_variant);
        }
        let style = theme.typography.body_medium;
        text(page.output.clone())
            .style(style)
            .color(theme.color_scheme.on_surface);
        let previous = current.previous;
        row().children(move || {
            let prev_read = read.clone();
            let mut earlier = previous.clone();
            let back = earlier.pop();
            button()
                .variant(ButtonVariant::Text)
                .enabled(back.is_some())
                .on_click(move || {
                    if let Some(cursor) = back {
                        prev_read.call((cursor, earlier.clone()));
                    }
                })
                .child(|| text(I18N.text("page-previous")));
            let mut later = previous.clone();
            let start = page.output_cursor;
            let next = page.next_output_cursor;
            later.push(start);
            let forward = read.clone();
            button()
                .variant(ButtonVariant::Text)
                .enabled(page.has_more_output)
                .on_click(move || forward.call((next, later.clone())))
                .child(|| text(I18N.text("page-next")));
            if !matches!(page.state, TerminalStatus::Exited | TerminalStatus::Failed)
                || current.failed
            {
                let refresh = read.clone();
                let cursors = previous.clone();
                button()
                    .variant(ButtonVariant::Text)
                    .on_click(move || refresh.call((start, cursors.clone())))
                    .child(|| text(I18N.text("terminal-output-refresh")));
            }
        });
    } else {
        button()
            .variant(ButtonVariant::Tonal)
            .on_click(move || read.call((0, Vec::new())))
            .child(|| text(I18N.text("terminal-output-open")));
    }
    if current.failed {
        text(I18N.text("terminal-output-unavailable"))
            .style(theme.typography.body_medium)
            .color(theme.color_scheme.on_surface_variant);
    }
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

/// Reveals natural-height content from zero or from a bottom-pinned preview.
#[derive(Clone, PartialEq)]
struct Reveal {
    fraction: f32,
    bottom_preview: Option<Dp>,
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
            let collapsed = self.bottom_preview.map_or(tessera_ui::Px::ZERO, |height| {
                height.to_px().min(size.height)
            });
            let height = collapsed
                + tessera_ui::Px(
                    ((size.height - collapsed).0 as f32 * self.fraction).round() as i32
                );
            result.size = tessera_ui::ComputedData {
                width: size.width,
                height,
            };
            let y = if self.bottom_preview.is_some() {
                height - size.height
            } else {
                tessera_ui::Px::ZERO
            };
            result.place_child(child, tessera_ui::PxPosition::new(tessera_ui::Px::ZERO, y));
        }
        Ok(result)
    }
}

/// Expands with an emphasized-decelerate height transition. Without a preview,
/// closed content is not composed and fades during the transition.
#[tessera]
fn expandable(open: bool, content: tessera_ui::RenderSlot, bottom_preview: Option<Dp>) {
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
    if fraction <= 0.0 && bottom_preview.is_none() {
        return;
    }
    let mut modifier = Modifier::new().fill_max_width().clip_to_bounds();
    if fraction < 1.0 && bottom_preview.is_none() {
        modifier = modifier.alpha(fraction);
    }
    boxed().modifier(modifier).children(move || {
        tessera_ui::layout::layout(Reveal {
            fraction,
            bottom_preview,
        })
        .child(move || content.render());
    });
}

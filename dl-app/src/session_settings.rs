//! Settings pages for agent capabilities, app-wide connections, automations and
//! archived sessions.
use super::{column, setting_card, settings_group, settings_panel, settings_save_error, surface};
use crate::{
    connections::{self, McpRoute, NtfyRoute, SecretEdit, SmtpRoute},
    host::{conversation_updates, with_backend},
    providers::{
        authorization_buttons, authorization_card, authorization_display, github_auth_cover,
    },
    res::I18N,
};
use dl_backend::{Actor, GithubEventSettings, GithubEventTask, GithubPullFilter};
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment},
    flow_row::flow_row,
    md3::{
        button::{ButtonVariant, button},
        button_groups::{
            ButtonGroupsController, ButtonGroupsSize, ButtonGroupsStyle, button_groups,
        },
        chip::chip,
        dialog::{basic_dialog, dialog},
        icon_button::{IconButtonSize, icon_button},
        list_item::{ListItemColors, ListItemDefaults, ListItemVerticalAlignment, list_item},
        material_icons::outlined,
        modifier::ModifierExt as _,
        scrollable::ScrollableController,
        switch::switch,
        text::text,
        text_field::{TextFieldLineLimit, text_field},
        theme::MaterialTheme,
    },
    row::row,
    shape_def::Shape,
    spacer::spacer,
};
use tessera_foundation::modifier::ModifierExt as _;
use tessera_shard::{shard, use_router};
use tessera_ui::{
    Callback, CallbackWith, Dp, Modifier, RenderSlotWith, State, key, launch_once, remember,
    tessera, use_context,
};

#[tessera]
pub(super) fn notes_content() {
    let revision = remember(|| 0_u64);
    let _ = revision.get();
    let authorized = with_backend(|b| Ok(b.notes_authorized())).unwrap_or(false);
    let failed = remember(|| false);
    settings_group(
        I18N.text("agent-capabilities"),
        vec![RenderSlotWith::new(move |shape| {
            toggle_row(
                shape,
                I18N.text("agent-notes"),
                authorized,
                CallbackWith::new(move |value: bool| {
                    if value != authorized {
                        failed.set(with_backend(|b| b.toggle_notes()).is_err());
                    }
                    revision.with_mut(|r| *r += 1);
                }),
            )
            .supporting(I18N.text("agent-notes-help"));
        })],
    );
    if failed.get() {
        settings_save_error();
    }
}

#[tessera]
pub(super) fn mcp_content() {
    let revision = remember(|| 0_u64);
    let refresh = Callback::new(move || revision.with_mut(|r| *r += 1));
    let shape = use_context::<MaterialTheme>().unwrap().get().shapes.large;
    key(revision.get(), move || mcp_card(shape, refresh));
}

#[tessera]
fn toggle_row(
    shape: Shape,
    headline: String,
    checked: bool,
    on_toggle: CallbackWith<bool>,
    supporting: Option<String>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let label = headline.clone();
    let item = list_item()
        .modifier(Modifier::new().fill_max_width())
        .shape(shape)
        .min_height(Dp(64.0))
        .vertical_alignment(ListItemVerticalAlignment::Center)
        .colors(ListItemColors {
            container_color: theme.color_scheme.surface_container_lowest,
            ..ListItemDefaults::colors(&theme.color_scheme)
        })
        .headline(headline)
        .trailing(move || {
            switch(checked)
                .accessibility_label(label.clone())
                .on_toggle(move |value| on_toggle.call(value));
        });
    if let Some(supporting) = supporting {
        item.supporting_text(supporting);
    }
}

#[tessera]
fn field(
    label: String,
    initial: String,
    update: CallbackWith<String>,
    secret: Option<bool>,
    multiline: Option<bool>,
    placeholder: Option<String>,
) {
    let input = text_field()
        .outlined()
        .modifier(Modifier::new().fill_max_width())
        .min_width(Dp::ZERO)
        .label(label.clone())
        .accessibility_label(label)
        .initial_text(initial)
        .line_limit(if multiline.unwrap_or(false) {
            TextFieldLineLimit::MultiLine
        } else {
            TextFieldLineLimit::SingleLine
        })
        .obfuscation_char_optional(secret.unwrap_or(false).then_some('•'))
        .on_change(move |value: String| {
            update.call(value.clone());
            value
        });
    if let Some(placeholder) = placeholder {
        input.placeholder(placeholder);
    }
    spacer().modifier(Modifier::new().height(Dp(12.0)));
}

#[tessera]
fn actions(
    save_label: String,
    save: Callback,
    enabled: bool,
    remove_label: Option<String>,
    remove: Option<Callback>,
) {
    row()
        .cross_axis_alignment(CrossAxisAlignment::Center)
        .children(move || {
            spacer().modifier(Modifier::new().weight(1.0));
            if let (Some(label), Some(remove)) = (remove_label.clone(), remove) {
                button()
                    .variant(ButtonVariant::Text)
                    .accessibility_label(label.clone())
                    .on_click_shared(remove)
                    .child(move || text(label.clone()));
                spacer().modifier(Modifier::new().width(Dp(8.0)));
            }
            let label = save_label.clone();
            button()
                .enabled(enabled)
                .accessibility_label(label.clone())
                .on_click_shared(save)
                .child(move || text(label.clone()));
        });
}

#[tessera]
fn section_label(label: String) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    text(label)
        .modifier(Modifier::new().padding_symmetric(Dp(4.0), Dp(8.0)))
        .style(theme.typography.label_large)
        .color(theme.color_scheme.primary);
}

#[tessera]
fn status_line(message: String, error: bool) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    text(message)
        .modifier(Modifier::new().padding_symmetric(Dp(4.0), Dp(4.0)))
        .style(theme.typography.body_small)
        .color(if error {
            theme.color_scheme.error
        } else {
            theme.color_scheme.on_surface_variant
        });
}

fn failure(error: anyhow::Error) -> String {
    I18N.format(
        "session-settings-error",
        [("reason", format!("{error:#}").into())],
    )
}

// ---------------------------------------------------------------- notices

#[derive(Clone, Default, PartialEq)]
struct NtfyDraft {
    server: String,
    topic: String,
    token: String,
}

#[derive(Clone, Default, PartialEq)]
struct SmtpDraft {
    relay: String,
    port: String,
    starttls: bool,
    sender: String,
    recipient: String,
    username: String,
    password: String,
}

fn secret_edit(value: &str) -> SecretEdit {
    if value.is_empty() {
        SecretEdit::Keep
    } else {
        SecretEdit::Set(value.to_owned())
    }
}

#[tessera]
fn ntfy_form(refresh: Callback, configured: bool) {
    let notices = connections::notices();
    let saved = notices.ntfy;
    let enabled = remember(move || !notices.ntfy_paused);
    let draft = remember({
        let saved = saved.clone();
        move || {
            saved.map_or(
                NtfyDraft {
                    server: "https://ntfy.sh".into(),
                    ..Default::default()
                },
                |r| NtfyDraft {
                    server: r.server,
                    topic: r.topic,
                    token: String::new(),
                },
            )
        }
    });
    let error = remember(|| None::<String>);
    let has_token = saved.as_ref().is_some_and(|r| r.token);
    {
        let current = draft.get();
        if configured {
            toggle_row(
                Shape::RECTANGLE,
                I18N.text("connection-notify-ntfy"),
                enabled.get(),
                CallbackWith::new(move |value| enabled.set(value)),
            );
        }
        field(
            I18N.text("notice-ntfy-server"),
            current.server.clone(),
            CallbackWith::new(move |v: String| draft.with_mut(|d| d.server = v)),
        );
        field(
            I18N.text("notice-ntfy-topic"),
            current.topic.clone(),
            CallbackWith::new(move |v: String| draft.with_mut(|d| d.topic = v)),
        );
        field(
            I18N.text("notice-token"),
            String::new(),
            CallbackWith::new(move |v: String| draft.with_mut(|d| d.token = v)),
        )
        .secret(true)
        .placeholder_optional(has_token.then(|| I18N.text("connection-secret-saved")));
        let save = Callback::new(move || {
            let d = draft.get();
            let route = NtfyRoute {
                server: d.server.trim().into(),
                topic: d.topic.trim().into(),
                token: false,
            };
            let result = with_backend(|b| {
                connections::set_ntfy(b, Some((route, secret_edit(&d.token), enabled.get())))
            });
            match result {
                Ok(()) => refresh.call(),
                Err(e) => error.set(Some(failure(e))),
            }
        });
        actions(
            I18N.text(if configured {
                "drawer-save"
            } else {
                "connection-connect"
            }),
            save,
            !current.topic.trim().is_empty() && !current.server.trim().is_empty(),
        );
        if let Some(message) = error.get() {
            status_line(message, true);
        }
    }
}

#[tessera]
fn smtp_form(refresh: Callback, configured: bool) {
    let notices = connections::notices();
    let saved = notices.smtp;
    let enabled = remember(move || !notices.smtp_paused);
    let draft = remember({
        let saved = saved.clone();
        move || {
            saved.map_or(
                SmtpDraft {
                    starttls: true,
                    ..Default::default()
                },
                |r| SmtpDraft {
                    relay: r.relay,
                    port: r.port.map(|p| p.to_string()).unwrap_or_default(),
                    starttls: r.starttls,
                    sender: r.sender,
                    recipient: r.recipient,
                    username: r.username.unwrap_or_default(),
                    password: String::new(),
                },
            )
        }
    });
    let error = remember(|| None::<String>);
    {
        let current = draft.get();
        if configured {
            toggle_row(
                Shape::RECTANGLE,
                I18N.text("connection-notify-mail"),
                enabled.get(),
                CallbackWith::new(move |value| enabled.set(value)),
            );
        }
        field(
            I18N.text("notice-smtp-recipient"),
            current.recipient.clone(),
            CallbackWith::new(move |v: String| draft.with_mut(|d| d.recipient = v)),
        );
        field(
            I18N.text("notice-smtp-sender"),
            current.sender.clone(),
            CallbackWith::new(move |v: String| draft.with_mut(|d| d.sender = v)),
        );
        field(
            I18N.text("notice-smtp-relay"),
            current.relay.clone(),
            CallbackWith::new(move |v: String| draft.with_mut(|d| d.relay = v)),
        );
        field(
            I18N.text("notice-smtp-port"),
            current.port.clone(),
            CallbackWith::new(move |v: String| draft.with_mut(|d| d.port = v)),
        )
        .placeholder(if current.starttls { "587" } else { "465" }.to_owned());
        let method = remember(tessera_components::md3::menus::MenuController::new);
        tessera_components::md3::menus::menu_anchor()
            .controller(method)
            .anchor_content(move || {
                button()
                    .variant(ButtonVariant::Outlined)
                    .on_click(move || method.with_mut(|menu| menu.open()))
                    .child(move || {
                        text(I18N.format(
                            "connection-encryption",
                            [(
                                "method",
                                (if current.starttls { "STARTTLS" } else { "TLS" }).into(),
                            )],
                        ))
                    });
            })
            .menu_content(move |_| {
                for (value, label) in [(true, "STARTTLS"), (false, "TLS")] {
                    super::default_models::menu_choice(
                        method,
                        label.to_owned(),
                        value == current.starttls,
                        move || draft.with_mut(|d| d.starttls = value),
                    );
                }
            });
        field(
            I18N.text("notice-smtp-username"),
            current.username.clone(),
            CallbackWith::new(move |v: String| draft.with_mut(|d| d.username = v)),
        );
        field(
            I18N.text("notice-smtp-password"),
            String::new(),
            CallbackWith::new(move |v: String| draft.with_mut(|d| d.password = v)),
        )
        .secret(true)
        .placeholder_optional(configured.then(|| I18N.text("connection-secret-saved")));
        spacer().modifier(Modifier::new().height(Dp(12.0)));
        let port = current.port.trim().parse::<u16>().ok();
        let port_ok = current.port.trim().is_empty() || port.is_some();
        let save = Callback::new(move || {
            let d = draft.get();
            let username = d.username.trim();
            let route = SmtpRoute {
                relay: d.relay.trim().into(),
                port: d.port.trim().parse().ok(),
                starttls: d.starttls,
                sender: d.sender.trim().into(),
                recipient: d.recipient.trim().into(),
                username: (!username.is_empty()).then(|| username.into()),
            };
            let password = if username.is_empty() {
                SecretEdit::Clear
            } else {
                secret_edit(&d.password)
            };
            match with_backend(|b| connections::set_smtp(b, Some((route, password, enabled.get()))))
            {
                Ok(()) => refresh.call(),
                Err(e) => error.set(Some(failure(e))),
            }
        });
        let ready = port_ok
            && ![&current.relay, &current.sender, &current.recipient]
                .iter()
                .any(|v| v.trim().is_empty());
        actions(
            I18N.text(if configured {
                "drawer-save"
            } else {
                "connection-connect"
            }),
            save,
            ready,
        );
        if let Some(message) = error.get() {
            status_line(message, true);
        }
    }
}

// ---------------------------------------------------------------- MCP

#[derive(Clone, Default, PartialEq)]
struct McpDraft {
    http: bool,
    program: String,
    args: String,
    endpoint: String,
    token: String,
}

#[tessera]
fn mcp_card(shape: Shape, refresh: Callback) {
    let saved = connections::mcp();
    let draft = remember({
        let saved = saved.clone();
        move || match saved {
            Some(McpRoute::Stdio { program, args }) => McpDraft {
                program,
                args: args.join("\n"),
                ..Default::default()
            },
            Some(McpRoute::Http { endpoint, .. }) => McpDraft {
                http: true,
                endpoint,
                ..Default::default()
            },
            None => McpDraft::default(),
        }
    });
    let transport = remember(move || {
        let mut controller = ButtonGroupsController::new();
        let http = draft.with(|d| d.http);
        controller.set_selected(0, !http);
        controller.set_selected(1, http);
        controller
    });
    let error = remember(|| None::<String>);
    let configured = saved.is_some();
    let has_token = matches!(saved, Some(McpRoute::Http { token: true, .. }));
    let catalog = with_backend(|b| Ok(connections::mcp_catalog(b)))
        .ok()
        .flatten();
    setting_card(shape, move || {
        let current = draft.get();
        let group = button_groups()
            .style(ButtonGroupsStyle::Connected)
            .variant(ButtonVariant::Filled)
            .size(ButtonGroupsSize::ExtraSmall)
            .selection_required(true)
            .controller(transport)
            .modifier(Modifier::new().fill_max_width());
        for (index, key) in ["mcp-stdio", "mcp-http"].into_iter().enumerate() {
            group.child(
                move || {
                    text(I18N.text(key));
                },
                move |selected| {
                    if selected {
                        draft.with_mut(|d| d.http = index == 1);
                    }
                },
            );
        }
        spacer().modifier(Modifier::new().height(Dp(12.0)));
        if current.http {
            field(
                I18N.text("mcp-endpoint"),
                current.endpoint.clone(),
                CallbackWith::new(move |v: String| draft.with_mut(|d| d.endpoint = v)),
            );
            field(
                I18N.text("notice-token"),
                String::new(),
                CallbackWith::new(move |v: String| draft.with_mut(|d| d.token = v)),
            )
            .secret(true)
            .placeholder_optional(has_token.then(|| I18N.text("notice-secret-kept")));
        } else {
            field(
                I18N.text("mcp-program"),
                current.program.clone(),
                CallbackWith::new(move |v: String| draft.with_mut(|d| d.program = v)),
            );
            field(
                I18N.text("mcp-args"),
                current.args.clone(),
                CallbackWith::new(move |v: String| draft.with_mut(|d| d.args = v)),
            )
            .multiline(true);
        }
        let ready = if current.http {
            !current.endpoint.trim().is_empty()
        } else {
            std::path::Path::new(current.program.trim()).is_absolute()
        };
        let save = Callback::new(move || {
            let d = draft.get();
            let (route, token) = if d.http {
                (
                    McpRoute::Http {
                        endpoint: d.endpoint.trim().into(),
                        token: false,
                    },
                    secret_edit(&d.token),
                )
            } else {
                (
                    McpRoute::Stdio {
                        program: d.program.trim().into(),
                        args: d
                            .args
                            .lines()
                            .map(str::trim)
                            .filter(|a| !a.is_empty())
                            .map(Into::into)
                            .collect(),
                    },
                    SecretEdit::Clear,
                )
            };
            match with_backend(|b| connections::set_mcp(b, Some((route, token)))) {
                Ok(()) => refresh.call(),
                Err(e) => error.set(Some(failure(e))),
            }
        });
        let remove = Callback::new(
            move || match with_backend(|b| connections::set_mcp(b, None)) {
                Ok(()) => refresh.call(),
                Err(e) => error.set(Some(failure(e))),
            },
        );
        actions(I18N.text("mcp-connect"), save, ready)
            .remove_label_optional(configured.then(|| I18N.text("mcp-disconnect")))
            .remove_optional(configured.then_some(remove));
        if let Some(message) = error.get() {
            status_line(message, true);
        } else if let Some(catalog) = &catalog {
            status_line(
                I18N.format(
                    "mcp-connected",
                    [("count", (catalog.tools.len() as i64).into())],
                ),
                false,
            );
            if !catalog.tools.is_empty() {
                let mut names = Vec::with_capacity(catalog.tools.len().min(MCP_OFFERS));
                for tool in catalog.tools.iter().take(MCP_OFFERS) {
                    names.push(tool.name.as_str());
                }
                status_line(
                    I18N.format("mcp-tools", [("names", names.join(", ").into())]),
                    false,
                );
            }
            if catalog.tools.len() > MCP_OFFERS {
                status_line(
                    I18N.format("mcp-offer-limit", [("count", (MCP_OFFERS as i64).into())]),
                    false,
                );
            }
        } else if configured {
            status_line(I18N.text("mcp-connecting"), false);
        }
    });
}

/// Workers see only the first tools of a catalog (DL.AgentMcp.WorkerNative.maxOffers).
const MCP_OFFERS: usize = 32;

// ---------------------------------------------------------------- timers

/// Repeat choices; "custom" opens a minutes field.
const TIMER_EVERY: [(Option<u64>, &str); 5] = [
    (None, "timer-once"),
    (Some(60), "timer-hourly"),
    (Some(1440), "timer-daily"),
    (Some(10080), "timer-weekly"),
    (Some(0), "timer-custom"),
];

/// Local wall-clock parts of a UTC millisecond.
fn local_parts(ms: u64) -> (i32, u8, u8, u8, u8) {
    use chrono::{Datelike, TimeZone, Timelike};
    let local = chrono::Local
        .timestamp_millis_opt(ms as i64)
        .single()
        .unwrap_or_else(chrono::Local::now);
    (
        local.year(),
        local.month() as u8,
        local.day() as u8,
        local.hour() as u8,
        local.minute() as u8,
    )
}

/// UTC milliseconds for a local date and time. Ambiguous or skipped local
/// times (daylight saving) fall back to the earlier of the two.
fn local_to_ms(year: i32, month: u8, day: u8, hour: u8, minute: u8) -> Option<u64> {
    use chrono::TimeZone;
    let naive = chrono::NaiveDate::from_ymd_opt(year, month.into(), day.into())?.and_hms_opt(
        hour.into(),
        minute.into(),
        0,
    )?;
    let local = chrono::Local
        .from_local_datetime(&naive)
        .earliest()
        .or_else(|| chrono::Local.from_local_datetime(&naive).latest())?;
    u64::try_from(local.timestamp_millis()).ok()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

// ---------------------------------------------------------------- archive

#[shard]
pub(crate) fn archived_sessions_page() {
    let router = use_router();
    let back = Callback::new(move || {
        router.with_mut(|router| {
            if router.len() > 1 {
                router.pop();
            }
        })
    });
    let revision = remember(|| 0_u64);
    let error = remember(|| None::<String>);
    settings_panel(I18N.text("archive-title"), move || {
        key(revision.get(), move || {
            let sessions = with_backend(|b| {
                Ok(b.session_records()
                    .into_iter()
                    .filter(|s| s.status != dl_backend::SessionStatus::Active)
                    .collect::<Vec<_>>())
            })
            .unwrap_or_default();
            let mut rows: Vec<RenderSlotWith<Shape>> = Vec::with_capacity(sessions.len().max(1));
            if sessions.is_empty() {
                rows.push(RenderSlotWith::new(|shape| {
                    setting_card(shape, || status_line(I18N.text("archive-none"), false));
                }));
            }
            for session in sessions {
                rows.push(RenderSlotWith::new(move |shape| {
                    archived_row(shape, session.core, session.title.clone(), revision, error);
                }));
            }
            settings_group(I18N.text("archive-sessions"), rows);
            if let Some(message) = error.get() {
                status_line(message, true);
            }
        });
    })
    .back_shared(back)
    .standalone(true)
    .window_chrome(true);
}

#[tessera]
fn archived_row(
    shape: Shape,
    core: Actor,
    title: String,
    revision: State<u64>,
    error: State<Option<String>>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    list_item()
        .modifier(Modifier::new().fill_max_width())
        .shape(shape)
        .vertical_alignment(ListItemVerticalAlignment::Center)
        .colors(ListItemColors {
            container_color: theme.color_scheme.surface_container_lowest,
            ..ListItemDefaults::colors(&theme.color_scheme)
        })
        .headline(title)
        .trailing(move || {
            button()
                .variant(ButtonVariant::Tonal)
                .on_click(move || match with_backend(|b| b.restore_session(core)) {
                    Ok(()) => revision.with_mut(|n| *n += 1),
                    Err(e) => error.set(Some(failure(e))),
                })
                .child(|| text(I18N.text("archive-restore")));
        });
}

// ---------------------------------------------------------------- github

/// GitHub OAuth sign-in, separate from Copilot's provider authorization.
#[tessera]
fn github_account_card(refresh: Callback) {
    let signed_in = connections::github_signed_in();
    let login = connections::github_login();
    let disconnect = remember(|| false);
    let code = remember(|| None::<String>);
    let next = remember(|| 0_u64);
    let active = remember(|| None::<u64>);
    let error = remember(|| None::<String>);
    if let Some(attempt) = active.get() {
        tessera_ui::launch(attempt, async move {
            let current = move || active.is_alive() && active.get() == Some(attempt);
            let result = async {
                let started = tessera_ui::on(tessera_ui::Dispatcher::Io, async move {
                    connections::github_device_start()
                })
                .await?;
                if !current() {
                    return Ok(());
                }
                code.set(Some(started.user_code.clone()));
                if let Err(e) = open::that_detached(connections::GITHUB_VERIFY_URL) {
                    error.set(Some(failure(e.into())));
                }
                let auth = tessera_ui::on(tessera_ui::Dispatcher::Io, async move {
                    connections::github_device_wait(&started, current)
                        .and_then(connections::identify_github)
                })
                .await?;
                if current() {
                    with_backend(|b| connections::set_github_authorization(b, Some(&auth)))?;
                }
                Ok(())
            }
            .await;
            if current() {
                active.set(None);
                code.set(None);
                match result {
                    Ok(()) => refresh.call(),
                    Err(e) => error.set(Some(failure(e))),
                }
            }
        });
    }
    authorization_card(I18N.text("github-account"), move || {
        let waiting = active.get().is_some();
        let challenge = code.get();
        let status = error.get().map_or_else(
            || {
                (
                    if signed_in {
                        login
                            .clone()
                            .unwrap_or_else(|| I18N.text("github-signed-in"))
                    } else {
                        I18N.text(if challenge.is_some() {
                            "github-device-waiting"
                        } else if waiting {
                            "providers-auth-starting"
                        } else {
                            "github-account"
                        })
                    },
                    false,
                )
            },
            |message| (message, true),
        );
        let has_challenge = challenge.is_some();
        if !signed_in && !waiting && !status.1 {
            connection_identity(I18N.text("github-title"));
        } else {
            authorization_display(status)
                .title(I18N.text("github-title"))
                .code_optional(challenge);
        }
        authorization_buttons(move || {
            if waiting {
                button()
                    .variant(ButtonVariant::Text)
                    .on_click(move || {
                        active.set(None);
                        code.set(None);
                        error.set(None);
                    })
                    .child(|| text(I18N.text("providers-auth-cancel")));
                button()
                    .variant(ButtonVariant::Outlined)
                    .enabled(has_challenge)
                    .on_click(
                        move || match open::that_detached(connections::GITHUB_VERIFY_URL) {
                            Ok(()) => error.set(None),
                            Err(e) => error.set(Some(failure(e.into()))),
                        },
                    )
                    .child(|| text(I18N.text("github-open-verification")));
            } else if signed_in {
                button()
                    .variant(ButtonVariant::Outlined)
                    .on_click(move || disconnect.set(true))
                    .child(|| text(I18N.text("connection-disconnect")));
            } else {
                button()
                    .on_click(move || {
                        error.set(None);
                        next.with_mut(|n| *n = n.wrapping_add(1));
                        active.set(Some(next.get()));
                    })
                    .child(|| text(I18N.text("github-sign-in")));
            }
        });
    })
    .heading_content(|| github_auth_cover());
    if disconnect.get() {
        confirm_disconnect(
            I18N.text("github-title"),
            "connection-disconnect-github".to_owned(),
            Callback::new(move || disconnect.set(false)),
            Callback::new(move || {
                disconnect.set(false);
                match with_backend(|b| connections::set_github_authorization(b, None)) {
                    Ok(()) => refresh.call(),
                    Err(e) => error.set(Some(failure(e))),
                }
            }),
        );
    }
}

// ---------------------------------------------------------------- notices

/// App-wide connections shown under the user's profile.
#[tessera]
pub(super) fn notice_settings() {
    let revision = remember(|| 0_u64);
    let refresh = Callback::new(move || revision.with_mut(|r| *r += 1));
    key(revision.get(), move || {
        github_account_card(refresh);
        spacer().modifier(Modifier::new().height(Dp(12.0)));
        notice_connection(true, refresh);
        spacer().modifier(Modifier::new().height(Dp(12.0)));
        notice_connection(false, refresh);
    });
}

#[tessera]
fn connection_identity(title: String) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    text(title)
        .style(theme.typography.title_medium)
        .modifier(Modifier::new().padding_symmetric(Dp(16.0), Dp(12.0)));
}

#[tessera]
fn confirm_disconnect(service: String, message: String, close: Callback, confirm: Callback) {
    let title = I18N.format("connection-disconnect-title", [("service", service.into())]);
    dialog(close)
        .accessibility_label(title.clone())
        .content(move || {
            basic_dialog()
                .headline(title.clone())
                .supporting_text(I18N.text(&message))
                .dismiss_button(move || {
                    button()
                        .variant(ButtonVariant::Text)
                        .on_click_shared(close)
                        .child(|| text(I18N.text("drawer-cancel")));
                })
                .confirm_button(move || {
                    button()
                        .on_click_shared(confirm)
                        .child(|| text(I18N.text("connection-disconnect")));
                });
        });
}

#[tessera]
fn notice_connection(mail: bool, refresh: Callback) {
    let notices = connections::notices();
    let identity = if mail {
        notices.smtp.map(|r| r.recipient)
    } else {
        notices.ntfy.map(|r| r.topic)
    };
    let configured = identity.is_some();
    let paused = if mail {
        notices.smtp_paused
    } else {
        notices.ntfy_paused
    };
    let label = if mail {
        "connection-mail"
    } else {
        "notice-ntfy"
    };
    let title = I18N.text(label);
    let edit = remember(|| false);
    let disconnect = remember(|| false);
    let error = remember(|| None::<String>);
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    authorization_card(title.clone(), move || {
        if let Some(identity) = &identity {
            list_item()
                .modifier(Modifier::new().fill_max_width())
                .headline(I18N.text(label))
                .supporting_text(format!(
                    "{} · {}",
                    identity,
                    I18N.text(if paused {
                        "connection-notify-off"
                    } else {
                        "connection-notify-on"
                    })
                ))
                .trailing(|| {
                    tessera_components::md3::icon::icon().painter(outlined::CHEVRON_RIGHT_SVG)
                })
                .on_click(move || edit.set(true));
        } else {
            connection_identity(I18N.text(label));
        }
        if let Some(message) = error.get() {
            status_line(message, true);
        }
        authorization_buttons(move || {
            if configured {
                button()
                    .variant(ButtonVariant::Outlined)
                    .on_click(move || disconnect.set(true))
                    .child(|| text(I18N.text("connection-disconnect")));
            } else {
                button()
                    .on_click(move || edit.set(true))
                    .child(|| text(I18N.text("connection-connect")));
            }
        });
    })
    .heading_content(move || {
        let cover = surface()
            .modifier(Modifier::new().fill_max_width().height(Dp(132.0)))
            .style(scheme.secondary_container.into())
            .content_alignment(Alignment::Center);
        if configured {
            cover.on_click(move || edit.set(true)).accessibility_label(
                I18N.format("connection-manage", [("service", I18N.text(label).into())]),
            );
        }
        cover.child(move || {
            tessera_components::md3::icon::icon()
                .painter(if mail {
                    outlined::MAIL_SVG
                } else {
                    outlined::NOTIFICATIONS_SVG
                })
                .size(Dp(52.0))
                .tint(scheme.on_secondary_container);
        });
    });
    if edit.get() {
        let close = Callback::new(move || edit.set(false));
        let save = Callback::new(move || {
            edit.set(false);
            refresh.call();
        });
        let title = I18N.format("connection-manage", [("service", title.clone().into())]);
        dialog(close)
            .accessibility_label(title.clone())
            .content(move || {
                basic_dialog()
                    .headline(title.clone())
                    .content(move || {
                        if mail {
                            smtp_form(save, configured);
                        } else {
                            ntfy_form(save, configured);
                        }
                    })
                    .dismiss_button(move || {
                        button()
                            .variant(ButtonVariant::Text)
                            .on_click_shared(close)
                            .child(|| text(I18N.text("drawer-cancel")));
                    });
            });
    }
    if disconnect.get() {
        confirm_disconnect(
            title,
            "connection-disconnect-notice".to_owned(),
            Callback::new(move || disconnect.set(false)),
            Callback::new(move || {
                disconnect.set(false);
                match with_backend(|b| {
                    if mail {
                        connections::set_smtp(b, None)
                    } else {
                        connections::set_ntfy(b, None)
                    }
                }) {
                    Ok(()) => refresh.call(),
                    Err(e) => error.set(Some(failure(e))),
                }
            }),
        );
    }
}

// ---------------------------------------------------------------- automations

#[derive(Clone, Copy, PartialEq)]
enum KindFilter {
    All,
    Timer,
    Github,
}

#[derive(Clone, Copy, PartialEq)]
enum TimeFilter {
    All,
    Day,
    Week,
}

/// What the create form is editing.
#[derive(Clone, PartialEq)]
enum Draft {
    Timer {
        core: Option<Actor>,
        content: String,
        /// UTC milliseconds of the first run.
        at_ms: u64,
        /// Repeat in minutes; `None` runs once, `Some(0)` is being typed.
        every: Option<u64>,
        custom: String,
        /// The schedule being edited, updated when saved.
        replace: Option<(Actor, u64)>,
    },
    Github {
        core: Option<Actor>,
        id: Option<u64>,
        settings: GithubEventSettings,
        interval: String,
    },
}

impl Draft {
    fn is_event(&self) -> bool {
        matches!(self, Self::Github { .. })
    }

    fn is_new(&self) -> bool {
        matches!(
            self,
            Self::Timer { replace: None, .. } | Self::Github { id: None, .. }
        )
    }

    fn dialog_title(&self) -> &'static str {
        if self.is_new() {
            "automation-create-title"
        } else if self.is_event() {
            "automation-event"
        } else {
            "automation-timer"
        }
    }
}

#[derive(Clone, PartialEq)]
enum Automation {
    Timer(dl_backend::timer::TimerEntry),
    Github(GithubEventTask),
}

impl Automation {
    fn core(&self) -> Actor {
        match self {
            Self::Timer(t) => t.core,
            Self::Github(task) => task.core,
        }
    }

    /// Rough card height, for balancing the two columns.
    fn weight(&self) -> usize {
        match self {
            Self::Timer(t) => 4 + t.timer.content.len() / 60,
            Self::Github(..) => 4,
        }
    }
}

fn active_sessions() -> Vec<(Actor, String)> {
    with_backend(|b| {
        Ok(b.session_records()
            .into_iter()
            .filter(|s| s.status == dl_backend::SessionStatus::Active)
            .map(|s| (s.core, s.title))
            .collect())
    })
    .unwrap_or_default()
}

fn relative(ms: u64) -> String {
    let minutes = ms.div_ceil(60_000);
    if minutes < 60 {
        I18N.format(
            "automation-in-minutes",
            [("count", (minutes as i64).into())],
        )
    } else if minutes < 60 * 24 {
        I18N.format(
            "automation-in-hours",
            [("count", ((minutes / 60) as i64).into())],
        )
    } else {
        I18N.format(
            "automation-in-days",
            [("count", ((minutes / 1440) as i64).into())],
        )
    }
}

fn every_label(ms: u64) -> String {
    let minutes = ms / 60_000;
    match minutes {
        60 => I18N.text("timer-hourly"),
        1440 => I18N.text("timer-daily"),
        10080 => I18N.text("timer-weekly"),
        m => I18N.format("automation-every-minutes", [("count", (m as i64).into())]),
    }
}

/// Every timer and GitHub source of every active session, as filterable cards.
#[tessera]
pub(super) fn automations_content() {
    let revision = remember(|| 0_u64);
    let updates = remember(conversation_updates);
    launch_once(async move {
        let Some((_, mut updates)) = updates.get() else {
            return;
        };
        while updates.changed().await.is_ok() {
            revision.with_mut(|n| *n = n.wrapping_add(1));
        }
    });
    let refresh = Callback::new(move || revision.with_mut(|n| *n = n.wrapping_add(1)));
    let session = remember(|| None::<Actor>);
    let kind = remember(|| KindFilter::All);
    let window = remember(|| TimeFilter::All);
    let draft = remember(|| None::<Draft>);
    let error = remember(|| None::<String>);
    let revision = revision.get();
    let sessions = active_sessions();
    let editor_sessions = sessions.clone();
    key(revision, move || {
        let sessions = sessions.clone();
        let now = now_ms();
        let mut items = Vec::new();
        for entry in with_backend(|b| b.all_timers()).unwrap_or_default() {
            if sessions.iter().any(|(core, _)| *core == entry.core) {
                items.push(Automation::Timer(entry));
            }
        }
        items.extend(
            with_backend(|b| b.github_event_tasks())
                .unwrap_or_default()
                .into_iter()
                .filter(|task| sessions.iter().any(|(core, _)| *core == task.core))
                .map(Automation::Github),
        );
        let horizon = match window.get() {
            TimeFilter::All => None,
            TimeFilter::Day => Some(now + 86_400_000),
            TimeFilter::Week => Some(now + 7 * 86_400_000),
        };
        items.retain(|item| {
            session.get().is_none_or(|core| item.core() == core)
                && match (kind.get(), item) {
                    (KindFilter::All, _) => true,
                    (KindFilter::Timer, Automation::Timer(_)) => true,
                    (KindFilter::Github, Automation::Github(..)) => true,
                    _ => false,
                }
                && match (horizon, item) {
                    (None, _) => true,
                    (Some(until), Automation::Timer(t)) => t.timer.next_at_ms <= until,
                    (Some(_), Automation::Github(..)) => false,
                }
        });
        let titles = sessions.clone();
        // Filters.
        flow_row()
            .modifier(Modifier::new().fill_max_width())
            .item_spacing(Dp(8.0))
            .line_spacing(Dp(8.0))
            .children(move || {
                session_picker(titles.clone(), session, true);
                for (value, label) in [
                    (KindFilter::All, "automation-all"),
                    (KindFilter::Timer, "automation-timers"),
                    (KindFilter::Github, "automation-event"),
                ] {
                    chip()
                        .filter(I18N.text(label))
                        .selected(kind.get() == value)
                        .on_click(move || kind.set(value));
                }
                for (value, label) in [
                    (TimeFilter::Day, "automation-day"),
                    (TimeFilter::Week, "automation-week"),
                ] {
                    chip()
                        .filter(I18N.text(label))
                        .selected(window.get() == value)
                        .on_click(move || {
                            window.set(if window.get() == value {
                                TimeFilter::All
                            } else {
                                value
                            })
                        });
                }
            });
        spacer().modifier(Modifier::new().height(Dp(12.0)));
        // Create.
        button()
            .variant(ButtonVariant::Tonal)
            .leading_icon(|| tessera_components::md3::icon::icon().painter(outlined::ADD_SVG))
            .on_click(move || {
                error.set(None);
                draft.set(Some(Draft::Timer {
                    core: session.get(),
                    content: String::new(),
                    at_ms: now_ms() + 60 * 60_000,
                    every: None,
                    custom: String::new(),
                    replace: None,
                }));
            })
            .child(|| text(I18N.text("automation-new")));
        spacer().modifier(Modifier::new().height(Dp(12.0)));
        if let Some(message) = error.get() {
            status_line(message, true);
        }
        if items.is_empty() {
            status_line(I18N.text("automation-none"), false);
            return;
        }
        // Masonry: each card goes to the shorter column.
        let mut columns: [Vec<Automation>; 2] = [Vec::new(), Vec::new()];
        let mut heights = [0usize; 2];
        for item in items {
            let target = usize::from(heights[1] < heights[0]);
            heights[target] += item.weight();
            columns[target].push(item);
        }
        let [left, right] = columns;
        row()
            .modifier(Modifier::new().fill_max_width())
            .children(move || {
                for (index, cards) in [left.clone(), right.clone()].into_iter().enumerate() {
                    if index == 1 {
                        spacer().modifier(Modifier::new().width(Dp(12.0)));
                    }
                    let titles = sessions.clone();
                    column()
                        .modifier(Modifier::new().weight(1.0))
                        .children(move || {
                            for card in cards.clone() {
                                let title = titles
                                    .iter()
                                    .find(|(core, _)| *core == card.core())
                                    .map(|(_, t)| t.clone())
                                    .unwrap_or_default();
                                automation_card(card, title, draft, refresh, error);
                                spacer().modifier(Modifier::new().height(Dp(12.0)));
                            }
                        });
                }
            });
    });
    // A background task can refresh the list while this editor is open.
    if let Some(title) = draft.with(|draft| draft.as_ref().map(Draft::dialog_title)) {
        let close = Callback::new(move || draft.set(None));
        dialog(close)
            .accessibility_label(I18N.text(title))
            .content(move || {
                draft_editor(editor_sessions.clone(), draft, refresh);
            });
    }
}

/// Chooses a session; with `any`, "all sessions" clears the choice.
#[tessera]
fn session_picker(sessions: Vec<(Actor, String)>, selected: State<Option<Actor>>, any: bool) {
    use tessera_components::md3::menus::{MenuController, MenuPlacement, menu_anchor, menu_item};
    use tessera_ui::modifier::FocusModifierExt as _;
    let menu = remember(MenuController::new);
    let anchor = remember(tessera_ui::LayoutCoordinates::default);
    let label = selected
        .get()
        .and_then(|core| sessions.iter().find(|(c, _)| *c == core))
        .map(|(_, t)| t.clone())
        .unwrap_or_else(|| {
            I18N.text(if any {
                "automation-all-sessions"
            } else {
                "automation-pick-session"
            })
        });
    menu_anchor()
        .controller(menu)
        .window_anchor(anchor)
        .placement(MenuPlacement::BelowStart)
        .anchor_content(move || {
            let label = label.clone();
            button()
                .variant(ButtonVariant::Outlined)
                .modifier(Modifier::new().on_layout_coordinates(move |c| {
                    anchor.set_if_changed(c);
                }))
                .trailing_icon(|| {
                    tessera_components::md3::icon::icon()
                        .painter(tessera_components::md3::material_icons::filled::EXPAND_MORE_SVG)
                })
                .on_click(move || menu.with_mut(MenuController::toggle))
                .child(move || text(label.clone()));
        })
        .menu_content(move |scope| {
            if any {
                menu_item()
                    .menu(scope.clone())
                    .label(I18N.text("automation-all-sessions"))
                    .on_click(move || selected.set(None));
            }
            for (core, title) in sessions.clone() {
                menu_item()
                    .menu(scope.clone())
                    .label(title)
                    .on_click(move || selected.set(Some(core)));
            }
        });
}

#[tessera]
fn automation_card(
    item: Automation,
    session: String,
    draft: State<Option<Draft>>,
    refresh: Callback,
    error: State<Option<String>>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    surface()
        .modifier(Modifier::new().fill_max_width())
        .shape(theme.shapes.large)
        .style(scheme.surface_container_lowest.into())
        .child(move || {
            let item = item.clone();
            let session = session.clone();
            column()
                .modifier(Modifier::new().fill_max_width().padding_all(Dp(16.0)))
                .children(move || {
                    let (asset, kind) = match &item {
                        Automation::Timer(_) => {
                            (outlined::SCHEDULE_SVG, I18N.text("automation-timer"))
                        }
                        Automation::Github(..) => {
                            (outlined::CODE_SVG, I18N.text("automation-event"))
                        }
                    };
                    let by_agent = matches!(&item, Automation::Timer(t) if t.by_agent);
                    row()
                        .modifier(Modifier::new().fill_max_width())
                        .cross_axis_alignment(CrossAxisAlignment::Center)
                        .children(move || {
                            tessera_components::md3::icon::icon()
                                .painter(asset.clone())
                                .size(Dp(18.0))
                                .tint(scheme.primary);
                            spacer().modifier(Modifier::new().width(Dp(8.0)));
                            text(kind.clone())
                                .modifier(Modifier::new().weight(1.0))
                                .style(theme.typography.label_large)
                                .color(scheme.primary);
                            if by_agent {
                                text(I18N.text("automation-by-agent"))
                                    .style(theme.typography.label_small)
                                    .color(scheme.on_surface_variant);
                            }
                        });
                    spacer().modifier(Modifier::new().height(Dp(8.0)));
                    match &item {
                        Automation::Timer(entry) => {
                            let t = &entry.timer;
                            text(t.content.clone())
                                .style(theme.typography.body_large)
                                .color(scheme.on_surface);
                            spacer().modifier(Modifier::new().height(Dp(8.0)));
                            let mut when = if t.paused {
                                I18N.text("automation-paused")
                            } else {
                                relative(t.next_at_ms.saturating_sub(now_ms()))
                            };
                            if let Some(ms) = t.interval_ms {
                                when = format!("{when} · {}", every_label(ms));
                            }
                            text(when)
                                .style(theme.typography.body_small)
                                .color(scheme.on_surface_variant);
                        }
                        Automation::Github(task) => {
                            text(task.settings.repository.clone())
                                .style(theme.typography.body_large)
                                .color(scheme.on_surface);
                            text(I18N.text(github_filter_label(task.settings.filter)))
                                .style(theme.typography.body_medium)
                                .color(scheme.on_surface_variant);
                            if task.paused || !connections::github_signed_in() || task.failed {
                                text(I18N.text(if task.paused {
                                    "automation-paused"
                                } else if !connections::github_signed_in() {
                                    "automation-reconnect"
                                } else {
                                    "automation-poll-failed"
                                }))
                                .style(theme.typography.body_small)
                                .color(scheme.on_surface_variant);
                            }
                        }
                    }
                    spacer().modifier(Modifier::new().height(Dp(12.0)));
                    let item = item.clone();
                    let session = session.clone();
                    row()
                        .modifier(Modifier::new().fill_max_width())
                        .cross_axis_alignment(CrossAxisAlignment::Center)
                        .children(move || {
                            chip().assist(session.clone());
                            spacer().modifier(Modifier::new().weight(1.0));
                            match item.clone() {
                                Automation::Timer(entry) => {
                                    let edit = entry.clone();
                                    icon_button()
                                        .standard()
                                        .size(IconButtonSize::Small)
                                        .icon(outlined::EDIT_SVG)
                                        .accessibility_label(I18N.text("automation-edit"))
                                        .on_click(move || {
                                            let t = &edit.timer;
                                            draft.set(Some(Draft::Timer {
                                                core: Some(edit.core),
                                                content: t.content.clone(),
                                                at_ms: t.next_at_ms,
                                                every: t.interval_ms.map(|ms| ms / 60_000),
                                                custom: String::new(),
                                                replace: Some((edit.core, t.id)),
                                            }))
                                        });
                                    let (core, id) = (entry.core, entry.timer.id);
                                    let paused = entry.timer.paused;
                                    task_pause_button(
                                        paused,
                                        Callback::new(move || {
                                            match with_backend(|b| b.pause_timer(core, id, !paused))
                                            {
                                                Ok(_) => refresh.call(),
                                                Err(e) => error.set(Some(failure(e))),
                                            }
                                        }),
                                    );
                                    icon_button()
                                        .standard()
                                        .size(IconButtonSize::Small)
                                        .icon(outlined::DELETE_SVG)
                                        .accessibility_label(I18N.text("timer-cancel"))
                                        .on_click(move || {
                                            match with_backend(|b| b.cancel_timer(core, id)) {
                                                Ok(_) => refresh.call(),
                                                Err(e) => error.set(Some(failure(e))),
                                            }
                                        });
                                }
                                Automation::Github(task) => {
                                    let (id, paused) = (task.id, task.paused);
                                    icon_button()
                                        .standard()
                                        .size(IconButtonSize::Small)
                                        .icon(outlined::EDIT_SVG)
                                        .accessibility_label(I18N.text("automation-edit"))
                                        .on_click(move || {
                                            draft.set(Some(Draft::Github {
                                                core: Some(task.core),
                                                id: Some(id),
                                                settings: task.settings.clone(),
                                                interval: task
                                                    .settings
                                                    .interval_minutes
                                                    .to_string(),
                                            }));
                                        });
                                    task_pause_button(
                                        paused,
                                        Callback::new(move || {
                                            match with_backend(|b| {
                                                b.pause_github_event_task(id, !paused)
                                            }) {
                                                Ok(_) => refresh.call(),
                                                Err(e) => error.set(Some(failure(e))),
                                            }
                                        }),
                                    );
                                    icon_button()
                                        .standard()
                                        .size(IconButtonSize::Small)
                                        .icon(outlined::DELETE_SVG)
                                        .accessibility_label(I18N.text("automation-delete"))
                                        .on_click(move || {
                                            match with_backend(|b| b.remove_github_event_task(id)) {
                                                Ok(_) => refresh.call(),
                                                Err(e) => error.set(Some(failure(e))),
                                            }
                                        });
                                }
                            }
                        });
                });
        });
}

#[tessera]
fn task_pause_button(paused: bool, action: Callback) {
    icon_button()
        .standard()
        .size(IconButtonSize::Small)
        .icon(if paused {
            outlined::PLAY_ARROW_SVG
        } else {
            outlined::PAUSE_SVG
        })
        .accessibility_label(I18N.text(if paused {
            "automation-resume"
        } else {
            "automation-pause"
        }))
        .on_click_shared(action);
}

/// The create or edit form. BasicDialog bounds its width and scrolls the body
/// independently of the actions.
#[tessera]
fn draft_editor(sessions: Vec<(Actor, String)>, draft: State<Option<Draft>>, refresh: Callback) {
    let Some(current) = draft.get() else {
        return;
    };
    let core = remember(|| match &current {
        Draft::Timer { core, .. } | Draft::Github { core, .. } => *core,
    });
    let error = remember(|| None::<String>);
    let close = Callback::new(move || draft.set(None));
    let panel = basic_dialog()
        .headline(I18N.text(current.dialog_title()))
        .dismiss_button(move || {
            button()
                .variant(ButtonVariant::Text)
                .on_click_shared(close)
                .child(|| text(I18N.text("drawer-cancel")));
        });
    if let Draft::Timer { content, at_ms, .. } = &current {
        let ready = core.get().is_some() && !content.trim().is_empty() && *at_ms > now_ms();
        panel.confirm_button(move || {
            button()
                .enabled(ready)
                .on_click(move || {
                    let Some(Draft::Timer {
                        content,
                        at_ms,
                        every,
                        replace,
                        ..
                    }) = draft.get()
                    else {
                        return;
                    };
                    let Some(target) = core.get() else {
                        return;
                    };
                    let schedule = dl_backend::timer::Schedule {
                        first_at_ms: at_ms,
                        interval_ms: every.map(|m| m * 60_000),
                        content: content.trim().into(),
                    };
                    let result = with_backend(|b| {
                        if let Some((old_core, id)) = replace {
                            b.edit_timer(old_core, id, target, schedule)?;
                        } else {
                            b.create_timer(target, schedule)?;
                        }
                        Ok(())
                    });
                    match result {
                        Ok(()) => {
                            draft.set(None);
                            refresh.call();
                        }
                        Err(e) => error.set(Some(failure(e))),
                    }
                })
                .child(|| text(I18N.text("automation-save")));
        });
    } else if let Draft::Github {
        settings, interval, ..
    } = &current
    {
        let ready = core.get().is_some()
            && settings.repository.trim().contains('/')
            && interval
                .parse::<u64>()
                .is_ok_and(|n| (1..=1440).contains(&n));
        panel.confirm_button(move || {
            button()
                .enabled(ready)
                .on_click(move || {
                    let (
                        Some(core),
                        Some(Draft::Github {
                            id,
                            mut settings,
                            interval,
                            ..
                        }),
                    ) = (core.get(), draft.get())
                    else {
                        return;
                    };
                    let Ok(minutes) = interval.parse() else {
                        return;
                    };
                    settings.repository = settings.repository.trim().to_owned();
                    settings.message = settings.message.trim().to_owned();
                    settings.interval_minutes = minutes;
                    match with_backend(|b| b.save_github_event_task(id, core, settings)) {
                        Ok(()) => {
                            draft.set(None);
                            error.set(None);
                            refresh.call();
                        }
                        Err(e) => error.set(Some(failure(e))),
                    }
                })
                .child(|| text(I18N.text("automation-save")));
        });
    }
    panel.content(move || {
        if current.is_new() {
            task_kind_picker(draft, error);
            spacer().modifier(Modifier::new().height(Dp(12.0)));
        }
        key(current.is_event(), || match current.clone() {
            Draft::Github {
                settings, interval, ..
            } => {
                event_type_picker();
                github_event_fields(draft, settings, interval);
            }
            Draft::Timer {
                content,
                at_ms,
                every,
                custom,
                ..
            } => {
                timer_fields(draft, content, at_ms, custom).every_optional(every);
            }
        });
        section_label(I18N.text("automation-destination"));
        session_picker(sessions.clone(), core, false);
        if let Some(message) = error.get() {
            status_line(message, true);
        }
    });
}

/// Keep both sets of unsaved fields while switching kinds in the create dialog.
#[tessera]
fn task_kind_picker(draft: State<Option<Draft>>, error: State<Option<String>>) {
    let alternate = remember(|| Draft::Github {
        core: None,
        id: None,
        interval: "15".into(),
        settings: GithubEventSettings {
            repository: String::new(),
            filter: GithubPullFilter::All,
            interval_minutes: 15,
            message: String::new(),
        },
    });
    let group = button_groups()
        .style(ButtonGroupsStyle::Connected)
        .size(ButtonGroupsSize::ExtraSmall)
        .selection_required(true);
    for (event, label) in [(false, "automation-timers"), (true, "automation-events")] {
        group.child(
            move || text(I18N.text(label)),
            move |selected| {
                if selected
                    && let Some(current) = draft.get()
                    && current.is_event() != event
                {
                    let next = alternate.get();
                    alternate.set(current);
                    draft.set(Some(next));
                    error.set(None);
                }
            },
        );
    }
}

#[tessera]
fn event_type_picker() {
    use tessera_components::md3::menus::{MenuController, menu_anchor};
    let menu = remember(MenuController::new);
    section_label(I18N.text("automation-event-type"));
    menu_anchor()
        .controller(menu)
        .anchor_content(move || {
            button()
                .variant(ButtonVariant::Outlined)
                .accessibility_label(I18N.text("automation-event-type"))
                .accessibility_description(I18N.text("github-title"))
                .trailing_icon(|| {
                    tessera_components::md3::icon::icon().painter(outlined::EXPAND_MORE_SVG)
                })
                .on_click(move || menu.with_mut(MenuController::open))
                .child(|| text(I18N.text("github-title")));
        })
        .menu_content(move |_| {
            super::default_models::menu_choice(
                menu,
                I18N.text("github-title"),
                true,
                Callback::noop(),
            );
        });
    spacer().modifier(Modifier::new().height(Dp(12.0)));
}

fn github_filter_label(filter: GithubPullFilter) -> &'static str {
    match filter {
        GithubPullFilter::All => "automation-pr-all",
        GithubPullFilter::Open => "automation-pr-open",
        GithubPullFilter::Closed => "automation-pr-closed",
    }
}

#[tessera]
fn github_event_fields(
    draft: State<Option<Draft>>,
    settings: GithubEventSettings,
    interval: String,
) {
    field(
        I18N.text("github-repository"),
        settings.repository.clone(),
        CallbackWith::new(move |value| {
            draft.with_mut(|d| {
                if let Some(Draft::Github { settings, .. }) = d {
                    settings.repository = value;
                }
            });
        }),
    );
    section_label(I18N.text("automation-event-filter"));
    let current = settings.filter;
    flow_row()
        .item_spacing(Dp(8.0))
        .line_spacing(Dp(4.0))
        .children(move || {
            for filter in [
                GithubPullFilter::All,
                GithubPullFilter::Open,
                GithubPullFilter::Closed,
            ] {
                chip()
                    .filter(I18N.text(github_filter_label(filter)))
                    .selected(current == filter)
                    .on_click(move || {
                        draft.with_mut(|d| {
                            if let Some(Draft::Github { settings, .. }) = d {
                                settings.filter = filter;
                            }
                        });
                    });
            }
        });
    spacer().modifier(Modifier::new().height(Dp(12.0)));
    field(
        I18N.text("automation-check-interval"),
        interval,
        CallbackWith::new(move |value| {
            draft.with_mut(|d| {
                if let Some(Draft::Github { interval, .. }) = d {
                    *interval = value;
                }
            });
        }),
    );
    status_line(I18N.text("automation-check-help"), false);
    field(
        I18N.text("timer-content"),
        settings.message.clone(),
        CallbackWith::new(move |value| {
            draft.with_mut(|d| {
                if let Some(Draft::Github { settings, .. }) = d {
                    settings.message = value;
                }
            });
        }),
    )
    .multiline(true);
    status_line(I18N.text("automation-event-message-help"), false);
}

#[tessera]
fn timer_fields(
    draft: State<Option<Draft>>,
    content: String,
    at_ms: u64,
    every: Option<u64>,
    custom: String,
) {
    field(
        I18N.text("timer-content"),
        content.clone(),
        CallbackWith::new(move |v: String| {
            draft.with_mut(|d| {
                if let Some(Draft::Timer { content, .. }) = d {
                    *content = v;
                }
            })
        }),
    )
    .multiline(true);
    section_label(I18N.text("timer-first"));
    when_picker(at_ms, draft);
    section_label(I18N.text("timer-repeat-label"));
    flow_row()
        .item_spacing(Dp(8.0))
        .line_spacing(Dp(4.0))
        .children(move || {
            for (value, label) in TIMER_EVERY {
                let selected = match value {
                    Some(0) => every.is_some_and(|m| !CUSTOM_FREE.contains(&m)),
                    other => every == other,
                };
                chip()
                    .filter(I18N.text(label))
                    .selected(selected)
                    .on_click(move || {
                        draft.with_mut(|d| {
                            if let Some(Draft::Timer { every, custom, .. }) = d {
                                *every = match value {
                                    // Keep a typed value when switching back.
                                    Some(0) => Some(custom.trim().parse().unwrap_or(30).max(1)),
                                    other => other,
                                };
                            }
                        })
                    });
            }
        });
    if every.is_some_and(|m| !CUSTOM_FREE.contains(&m)) {
        field(
            I18N.text("timer-custom-minutes"),
            custom.clone(),
            CallbackWith::new(move |v: String| {
                draft.with_mut(|d| {
                    if let Some(Draft::Timer { every, custom, .. }) = d {
                        *custom = v.clone();
                        if let Ok(minutes) = v.trim().parse::<u64>()
                            && minutes >= 1
                        {
                            *every = Some(minutes);
                        }
                    }
                })
            }),
        );
    }
    if at_ms <= now_ms() {
        status_line(I18N.text("timer-past"), true);
    }
}

/// Repeat values that have their own chip; anything else is "custom".
const CUSTOM_FREE: [u64; 3] = [60, 1440, 10080];

/// Date and time of the first run, each opening its own picker dialog.
#[tessera]
fn when_picker(at_ms: u64, draft: State<Option<Draft>>) {
    use tessera_components::md3::{
        date_picker::{CalendarDate, DatePickerController, date_picker_dialog},
        time_picker::{TimePickerController, time_picker_dialog},
    };
    let (year, month, day, hour, minute) = local_parts(at_ms);
    let picking_date = remember(|| false);
    let picking_time = remember(|| false);
    let set = move |year: i32, month: u8, day: u8, hour: u8, minute: u8| {
        if let Some(ms) = local_to_ms(year, month, day, hour, minute) {
            draft.with_mut(|d| {
                if let Some(Draft::Timer { at_ms, .. }) = d {
                    *at_ms = ms;
                }
            });
        }
    };
    flow_row()
        .item_spacing(Dp(8.0))
        .line_spacing(Dp(4.0))
        .cross_axis_alignment(CrossAxisAlignment::Center)
        .children(move || {
            button()
                .variant(ButtonVariant::Outlined)
                .leading_icon(|| {
                    tessera_components::md3::icon::icon().painter(outlined::CALENDAR_MONTH_SVG)
                })
                .on_click(move || picking_date.set(true))
                .child(move || text(format!("{year:04}-{month:02}-{day:02}")));
            button()
                .variant(ButtonVariant::Outlined)
                .leading_icon(|| {
                    tessera_components::md3::icon::icon().painter(outlined::SCHEDULE_SVG)
                })
                .on_click(move || picking_time.set(true))
                .child(move || text(format!("{hour:02}:{minute:02}")));
        });
    if picking_date.get() {
        let controller = remember(|| {
            DatePickerController::new(
                CalendarDate::new(year, month, day),
                None,
                1970..=2100,
                None,
                None,
                Default::default(),
            )
        });
        let close = Callback::new(move || picking_date.set(false));
        dialog(close)
            .padding(Dp::ZERO)
            .accessibility_label(I18N.text("timer-pick-date"))
            .content(move || {
                let scroll = remember(ScrollableController::new);
                column()
                    .modifier(Modifier::new().vertical_scroll(scroll))
                    .children(move || {
                        date_picker_dialog()
                            .controller(controller)
                            .title(I18N.text("timer-pick-date"))
                            .dismiss_button(move || {
                                picker_action(I18N.text("worker-retire-cancel"), close)
                            })
                            .confirm_button(move || {
                                picker_action(I18N.text("timer-picker-confirm"), move || {
                                    if let Some(date) =
                                        controller.with(DatePickerController::selected_date)
                                    {
                                        set(date.year(), date.month(), date.day(), hour, minute);
                                        close.call();
                                    }
                                });
                            });
                    });
            });
    }
    if picking_time.get() {
        let controller =
            remember(|| TimePickerController::new(hour, minute, true, Default::default()));
        let close = Callback::new(move || picking_time.set(false));
        dialog(close)
            .accessibility_label(I18N.text("timer-pick-time"))
            .content(move || {
                let scroll = remember(ScrollableController::new);
                column()
                    .modifier(Modifier::new().vertical_scroll(scroll))
                    .children(move || {
                        time_picker_dialog()
                            .controller(controller)
                            .title(I18N.text("timer-pick-time"))
                            .dismiss_button(move || {
                                picker_action(I18N.text("worker-retire-cancel"), close)
                            })
                            .confirm_button(move || {
                                picker_action(I18N.text("timer-picker-confirm"), move || {
                                    let (h, m) = controller.with(|c| (c.hour(), c.minute()));
                                    set(year, month, day, h, m);
                                    close.call();
                                });
                            });
                    });
            });
    }
}

#[tessera]
fn picker_action(label: String, action: Callback) {
    button()
        .variant(ButtonVariant::Text)
        .on_click_shared(action)
        .child(move || text(label.clone()));
}

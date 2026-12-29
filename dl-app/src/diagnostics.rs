use crate::{host::conversation_updates, res::I18N};
use dl_backend::{Actor, Backend};
use std::sync::{Mutex, Weak};
use tessera_components::md3::{
    button::{ButtonVariant, button},
    dialog::{DialogController, basic_dialog, dialog},
    text::text,
    theme::MaterialTheme,
};
use tessera_ui::{Callback, launch_once, remember, tessera, use_context};

#[derive(Clone)]
enum Export {
    Ready,
    Saving,
    Saved,
    Failed(String),
}

#[cfg(not(target_family = "wasm"))]
use tessera_ui::{Dispatcher, on};

async fn save(core: Actor, backend: Option<Weak<Mutex<Backend>>>) -> anyhow::Result<bool> {
    let mut picker = rfd::AsyncFileDialog::new()
        .set_title(I18N.text("diagnostics-export"))
        .set_file_name(format!("dl-session-{core}-diagnostics.json"))
        .add_filter("JSON", &["json"]);
    if let Some(ctx) = tessera_ui::PluginContext::current() {
        picker = picker.set_parent(ctx.window());
    }
    let Some(file) = picker.save_file().await else {
        return Ok(false);
    };
    #[cfg(not(target_family = "wasm"))]
    {
        let path = file.path().to_owned();
        on(Dispatcher::Io, async move {
            use anyhow::Context;
            let backend = backend
                .and_then(|b| b.upgrade())
                .context("Backend unavailable")?;
            let file = std::fs::File::create(path)?;
            let mut writer = std::io::BufWriter::new(file);
            let backend = backend
                .lock()
                .map_err(|_| anyhow::anyhow!("Backend unavailable"))?;
            backend.write_session_diagnostics(core, &mut writer)?;
            std::io::Write::flush(&mut writer)?;
            Ok(true)
        })
        .await
    }
    #[cfg(target_family = "wasm")]
    {
        use anyhow::Context;
        let bytes = {
            let backend = backend
                .and_then(|b| b.upgrade())
                .context("Backend unavailable")?;
            let backend = backend
                .lock()
                .map_err(|_| anyhow::anyhow!("Backend unavailable"))?;
            let mut out = Vec::new();
            backend.write_session_diagnostics(core, &mut out)?;
            out
        };
        file.write(&bytes).await?;
        Ok(true)
    }
}

#[tessera]
pub(crate) fn export_button(core: Actor, requested: tessera_ui::State<bool>, show_button: bool) {
    let controller = remember(|| DialogController::new(false));
    let state = remember(|| Export::Ready);
    let backend = remember(|| conversation_updates().map(|(backend, _)| backend));
    let current = state.get();
    let saving = matches!(current, Export::Saving);
    let saved = matches!(current, Export::Saved);
    if saving {
        launch_once(async move {
            state.set(match save(core, backend.get()).await {
                Ok(true) => Export::Saved,
                Ok(false) => Export::Ready,
                Err(error) => Export::Failed(format!("{error:#}")),
            });
        });
    }
    if requested.get() {
        state.set(Export::Ready);
        controller.with_mut(DialogController::open);
        requested.set(false);
    }
    if show_button {
        button()
            .variant(ButtonVariant::Text)
            .accessibility_label(I18N.text("diagnostics-export"))
            .on_click(move || {
                state.set(Export::Ready);
                controller.with_mut(DialogController::open);
            })
            .child(|| text(I18N.text("diagnostics-export")));
    }

    let dismiss = Callback::new(move || {
        if !saving {
            controller.with_mut(DialogController::close);
        }
    });
    let theme = use_context::<MaterialTheme>().unwrap().get();
    dialog(dismiss)
        .controller(controller)
        .accessibility_label(I18N.text("diagnostics-export"))
        .content(move || {
            let current = current.clone();
            basic_dialog()
                .headline(I18N.text("diagnostics-export"))
                .content(move || match &current {
                    Export::Ready => {
                        text(I18N.text("diagnostics-warning"));
                    }
                    Export::Saving => {
                        text(I18N.text("diagnostics-saving"));
                    }
                    Export::Saved => {
                        text(I18N.text("diagnostics-saved"));
                    }
                    Export::Failed(reason) => {
                        text(I18N.format("diagnostics-error", [("reason", reason.clone().into())]))
                            .color(theme.color_scheme.error);
                    }
                })
                .dismiss_button(move || {
                    button()
                        .variant(ButtonVariant::Text)
                        .enabled(!saving)
                        .on_click_shared(dismiss)
                        .child(move || {
                            text(I18N.text(if saved {
                                "diagnostics-done"
                            } else {
                                "drawer-cancel"
                            }))
                        });
                })
                .confirm_button(move || {
                    if !saved {
                        button()
                            .variant(ButtonVariant::Text)
                            .enabled(!saving)
                            .on_click(move || state.set(Export::Saving))
                            .child(|| text(I18N.text("diagnostics-save")));
                    }
                });
        });
}

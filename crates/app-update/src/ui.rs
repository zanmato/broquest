//! The update dialog, the release notes dialog, the title bar button and the
//! notifications, on gpui-component.

use crate::release::{self, ReleaseInfo};
use crate::{CheckAnswer, InstallMethod, UpdateEvent, UpdateState, Updater};
use gpui::{
    App, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Sizable as _, StyledExt as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    notification::{Notification, NotificationType},
    text::TextView,
    v_flex,
};

/// Every text the updater shows. `{app}`, `{version}` (the release's),
/// `{current}` (the running one) and `{error}` are filled in where they apply.
/// An app with translations builds one from its catalog.
#[derive(Clone, Debug)]
pub struct UpdateStrings {
    pub dialog_title: SharedString,
    pub dialog_message: SharedString,
    /// Under the message for an install a Debian package owns.
    pub system_package_hint: SharedString,
    /// Under the message for an install that cannot update itself.
    pub manual_hint: SharedString,
    pub release_notes: SharedString,
    pub no_release_notes: SharedString,
    pub update_and_restart: SharedString,
    pub open_release_page: SharedString,
    pub later: SharedString,
    pub skip_version: SharedString,
    pub close: SharedString,
    pub whats_new_title: SharedString,
    pub button_update: SharedString,
    pub button_update_tooltip: SharedString,
    pub button_updating: SharedString,
    pub updated_notification: SharedString,
    pub up_to_date: SharedString,
    /// The answer to Check for Updates on an install a package manager owns.
    pub managed: SharedString,
    pub check_failed: SharedString,
    pub update_failed: SharedString,
}

impl Default for UpdateStrings {
    fn default() -> Self {
        Self {
            dialog_title: "Update available".into(),
            dialog_message: "{app} {version} is available. You have {current}.".into(),
            system_package_hint:
                "{app} was installed as a system package, so updating asks for your password."
                    .into(),
            manual_hint:
                "This copy of {app} can't update itself. Get {version} from the release page."
                    .into(),
            release_notes: "Release notes".into(),
            no_release_notes: "This release has no notes.".into(),
            update_and_restart: "Update and Restart".into(),
            open_release_page: "Open Release Page".into(),
            later: "Later".into(),
            skip_version: "Skip This Version".into(),
            close: "Close".into(),
            whats_new_title: "What's new in {app} {version}".into(),
            button_update: "Update".into(),
            button_update_tooltip: "{app} {version} is available".into(),
            button_updating: "Updating".into(),
            updated_notification: "Updated to {version}. Click to see what's new.".into(),
            up_to_date: "{app} {current} is the latest version.".into(),
            managed: "{app} was installed with Nix, so update it through Nix.".into(),
            check_failed: "Couldn't check for updates: {error}".into(),
            update_failed: "Couldn't update: {error}".into(),
        }
    }
}

/// Fills the placeholders of `template`.
fn fill(template: &str, values: &[(&str, &str)]) -> SharedString {
    values
        .iter()
        .fold(template.to_string(), |text, (key, value)| {
            text.replace(&format!("{{{key}}}"), value)
        })
        .into()
}

/// Wires the updater into the app's root view: re-renders it as the state
/// changes (for [`update_button`]), opens the dialog when a release is
/// offered, answers checks the user asked for, and announces an update applied
/// on the previous run. Keep the subscriptions with the view.
pub fn attach<V: 'static>(window: &mut Window, cx: &mut Context<V>) -> Vec<Subscription> {
    let Some(updater) = Updater::global(cx) else {
        return Vec::new();
    };
    let subscriptions = vec![
        cx.observe(&updater, |_, _, cx| cx.notify()),
        cx.subscribe_in(&updater, window, |_, updater, event, window, cx| {
            let show: fn(&Entity<Updater>, &mut Window, &mut App) = match event {
                UpdateEvent::Prompt => show_prompt,
                UpdateEvent::Answer => show_answer,
            };
            // The active window takes it now, any other a frame later, by
            // when there is nothing left if the active one showed it.
            if window.is_window_active() {
                show(updater, window, cx);
            } else {
                let updater = updater.clone();
                window.defer(cx, move |window, cx| show(&updater, window, cx));
            }
        }),
    ];

    // A release found before this view existed, and the previous run's update.
    window.defer(cx, move |window, cx| {
        show_prompt(&updater, window, cx);
        let Some(_) = updater.update(cx, |updater, _| updater.take_updated_from()) else {
            return;
        };
        let config = updater.read(cx).config.clone();
        let version = config.current_version;
        window.push_notification(
            Notification::new()
                .message(fill(
                    &config.strings.updated_notification,
                    &[("app", &config.app_name), ("version", version)],
                ))
                .with_type(NotificationType::Success)
                .on_click(move |_, window, cx| open_release_notes(version, window, cx)),
            cx,
        );
    });
    subscriptions
}

fn show_answer(updater: &Entity<Updater>, window: &mut Window, cx: &mut App) {
    let Some(answer) = updater.update(cx, |updater, _| updater.take_answer()) else {
        return;
    };
    let config = &updater.read(cx).config;
    let (app, current) = (config.app_name.as_ref(), config.current_version);
    let (kind, message) = match answer {
        CheckAnswer::UpToDate => (
            NotificationType::Info,
            fill(
                &config.strings.up_to_date,
                &[("app", app), ("current", current)],
            ),
        ),
        CheckAnswer::Managed => (
            NotificationType::Info,
            fill(&config.strings.managed, &[("app", app)]),
        ),
        CheckAnswer::Failed(error) => (
            NotificationType::Error,
            fill(&config.strings.check_failed, &[("error", &error)]),
        ),
    };
    window.push_notification((kind, message), cx);
}

fn show_prompt(updater: &Entity<Updater>, window: &mut Window, cx: &mut App) {
    if let Some(release) = updater.update(cx, |updater, _| updater.take_prompt()) {
        open_update_dialog(updater.clone(), release, window, cx);
    }
}

/// Checks now, from a menu: the answer is the dialog or a notification.
pub fn check_for_updates(cx: &mut App) {
    if let Some(updater) = Updater::global(cx) {
        updater.update(cx, |updater, cx| updater.check_now(cx).detach());
    }
}

/// The title bar button: while a release is offered it opens the dialog, and
/// it spins while the update runs. It comes outlined and small, for the app
/// to size further to its title bar.
pub fn update_button(cx: &App) -> Option<Button> {
    let updater = Updater::global(cx)?;
    let this = updater.read(cx);
    let strings = &this.config.strings;
    let button = Button::new("app-update").outline().small();
    if let UpdateState::Updating(_) = this.state() {
        return Some(button.label(strings.button_updating.clone()).loading(true));
    }
    let release = this.offered()?.clone();
    let tooltip = fill(
        &strings.button_update_tooltip,
        &[
            ("app", &this.config.app_name),
            ("version", &release.version),
        ],
    );
    Some(
        button
            .label(strings.button_update.clone())
            .tooltip(tooltip)
            .on_click(move |_, window, cx| {
                open_update_dialog(updater.clone(), release.clone(), window, cx);
            }),
    )
}

/// The release notes, scrolling inside the dialog when they are long.
fn notes_view(
    id: &'static str,
    notes: Option<SharedString>,
    fallback: &SharedString,
    cx: &App,
) -> impl IntoElement {
    div()
        .id(id)
        .max_h(px(360.))
        .overflow_y_scroll()
        .p_3()
        .rounded(cx.theme().radius)
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().secondary)
        .child(match notes {
            Some(notes) => TextView::markdown(SharedString::from(format!("{id}-text")), notes)
                .into_any_element(),
            None => div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(fallback.clone())
                .into_any_element(),
        })
}

fn open_update_dialog(
    updater: Entity<Updater>,
    release: ReleaseInfo,
    window: &mut Window,
    cx: &mut App,
) {
    let this = updater.read(cx);
    let config = this.config.clone();
    let method = this.method.clone();
    let strings = config.strings.clone();
    let values = [
        ("app", config.app_name.as_ref()),
        ("version", release.version.as_str()),
        ("current", config.current_version),
    ];
    let message = fill(&strings.dialog_message, &values);
    let hint = match method {
        InstallMethod::Replace => None,
        InstallMethod::Deb => Some(fill(&strings.system_package_hint, &values)),
        InstallMethod::Managed | InstallMethod::Manual => Some(fill(&strings.manual_hint, &values)),
    };
    let primary = match method {
        InstallMethod::Managed | InstallMethod::Manual => strings.open_release_page.clone(),
        _ => strings.update_and_restart.clone(),
    };

    window.open_dialog(cx, move |dialog, _, cx| {
        let skip = {
            let updater = updater.clone();
            let version = release.version.clone();
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                updater.update(cx, |updater, cx| updater.skip(&version, cx));
                window.close_dialog(cx);
            }
        };
        let update = {
            let updater = updater.clone();
            let failed = strings.update_failed.clone();
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                let task = updater.update(cx, |updater, cx| updater.update_and_restart(cx));
                let failed = failed.clone();
                window
                    .spawn(cx, async move |cx| {
                        let Err(error) = task.await else {
                            return;
                        };
                        let message = fill(&failed, &[("error", &format!("{error:#}"))]);
                        cx.update(|window, cx| {
                            window.push_notification((NotificationType::Error, message), cx);
                        })
                        .ok();
                    })
                    .detach();
                true
            }
        };
        dialog
            .title(strings.dialog_title.clone())
            .w(px(600.))
            .child(
                v_flex()
                    .gap_3()
                    .child(div().text_sm().child(message.clone()))
                    .when_some(hint.clone(), |this, hint| {
                        this.child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(hint),
                        )
                    })
                    .child(
                        div()
                            .text_sm()
                            .font_medium()
                            .child(strings.release_notes.clone()),
                    )
                    .child(notes_view(
                        "app-update-notes",
                        release.notes.clone(),
                        &strings.no_release_notes,
                        cx,
                    )),
            )
            .footer(
                DialogFooter::new()
                    .justify_between()
                    .child(
                        Button::new("app-update-skip")
                            .label(strings.skip_version.clone())
                            .ghost()
                            .on_click(skip),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                DialogClose::new().child(
                                    Button::new("app-update-later")
                                        .label(strings.later.clone())
                                        .outline(),
                                ),
                            )
                            .child(
                                DialogAction::new().child(
                                    Button::new("app-update-install")
                                        .label(primary.clone())
                                        .primary(),
                                ),
                            ),
                    ),
            )
            .on_ok(move |event, window, cx| update(event, window, cx))
    });
}

/// Fetches the notes of `version` from GitHub and shows them, or opens the
/// release page when they cannot be fetched.
pub fn open_release_notes(version: &str, window: &mut Window, cx: &mut App) {
    let Some(updater) = Updater::global(cx) else {
        return;
    };
    let config = updater.read(cx).config.clone();
    let version = version.to_string();
    let fetch = {
        let config = config.clone();
        let version = version.clone();
        smol::unblock(move || release::by_version(&config, &version))
    };
    window
        .spawn(cx, async move |cx| {
            let result = fetch.await;
            cx.update(|window, cx| match result {
                Ok(release) => show_release_notes(&config, release, window, cx),
                Err(error) => {
                    tracing::warn!("Failed to fetch the notes of {version}: {error:#}");
                    cx.open_url(&release::release_url(&config, &version));
                }
            })
            .ok();
        })
        .detach();
}

fn show_release_notes(
    config: &crate::UpdateConfig,
    release: ReleaseInfo,
    window: &mut Window,
    cx: &mut App,
) {
    let strings = config.strings.clone();
    let title = fill(
        &strings.whats_new_title,
        &[("app", &config.app_name), ("version", &release.version)],
    );
    window.open_dialog(cx, move |dialog, _, cx| {
        let url = release.url.clone();
        dialog
            .title(title.clone())
            .w(px(600.))
            .child(notes_view(
                "app-update-whats-new",
                release.notes.clone(),
                &strings.no_release_notes,
                cx,
            ))
            .footer(
                DialogFooter::new()
                    .justify_between()
                    .child(
                        Button::new("app-update-release-page")
                            .label(strings.open_release_page.clone())
                            .ghost()
                            .on_click(move |_, _, cx| cx.open_url(&url)),
                    )
                    .child(
                        DialogClose::new().child(
                            Button::new("app-update-close")
                                .label(strings.close.clone())
                                .primary(),
                        ),
                    ),
            )
    });
}

#[cfg(test)]
mod tests {
    use super::fill;

    #[test]
    fn fill_replaces_every_placeholder() {
        assert_eq!(
            fill(
                "{app} {version} is available. You have {current}.",
                &[
                    ("app", "Broquest"),
                    ("version", "0.1.16"),
                    ("current", "0.1.15")
                ]
            )
            .as_ref(),
            "Broquest 0.1.16 is available. You have 0.1.15."
        );
    }
}

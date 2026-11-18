use crate::ui::resizable::{h_resizable, resizable_panel};
use gpui::{
    Action, App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, Menu, MenuItem, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, actions, div, prelude::FluentBuilder,
    px, svg,
};
use gpui_kit::component::{
    ActiveTheme, Icon, Sizable as _, ThemeRegistry, TitleBar, WindowExt,
    button::{Button, ButtonVariants as _},
    global_state::GlobalState,
    h_flex,
    kbd::Kbd,
    menu::AppMenuBar,
    notification::{Notification, NotificationType},
    v_flex,
};

#[allow(unused_imports)]
use crate::requests::{
    CloseAllTabs, CloseOtherTabs, CloseScope, CloseTab, CloseTabsToTheLeft, CloseTabsToTheRight,
    NextTab, PrevTab,
};
use crate::{
    app_database::{AppDatabase, CollectionData, UserSetting},
    app_events::AppEvent,
    app_settings::AppSettings,
    collections::{CollectionManager, CollectionManagerEvent, CollectionsPanel},
    domain::{AuthType, HttpMethod, RequestData},
    history::HistoryPanel,
    requests::{EditorPanel, OpenTabsPanel},
    result_ext::ResultExt,
    session::{SESSION_KEY, Session},
    update_manager::{UpdateManager, UpdateState},
};

/// Corner radius of the sidebar and editor cards. Matches the reference
/// design; the theme's own `radius` (6px) is used for controls inside them.
pub(crate) const PANEL_RADIUS: gpui::Pixels = px(8.);

/// Gap between the window edge and the cards, and between the cards. Each side
/// of a split contributes half so the two cards end up `PANEL_GAP` apart.
pub(crate) const PANEL_GAP: gpui::Pixels = px(6.);

/// Width of the icon rail on the left edge of the sidebar card. It is the
/// only part of the sidebar that stays visible while collapsed.
pub(crate) const SIDEBAR_RAIL_WIDTH: gpui::Pixels = px(42.);

actions!(
    broquest_app,
    [
        Quit,
        OpenNewCollectionTab,
        OpenCollection,
        OpenSettings,
        ToggleCommandPalette,
        NewScratchRequest
    ]
);

#[derive(Action, Clone, PartialEq)]
#[action(namespace = broquest_app, no_json)]
pub(crate) struct SwitchTheme(pub(crate) SharedString);

#[derive(Action, Clone, PartialEq)]
#[action(namespace = broquest_app, no_json)]
pub(crate) struct OpenRequestFromPalette {
    pub(crate) collection_path: SharedString,
    pub(crate) request_name: SharedString,
}

/// Which view is active in the sidebar, selected from the icon rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarTab {
    Collections,
    OpenTabs,
    History,
}

impl SidebarTab {
    /// Rail order, top to bottom.
    const ALL: [SidebarTab; 3] = [Self::Collections, Self::OpenTabs, Self::History];

    fn label(self) -> &'static str {
        match self {
            Self::Collections => "Collections",
            Self::OpenTabs => "Open Tabs",
            Self::History => "History",
        }
    }

    fn icon(self) -> crate::ui::icon::IconName {
        match self {
            Self::Collections => crate::ui::icon::IconName::Folder,
            Self::OpenTabs => crate::ui::icon::IconName::Files,
            Self::History => crate::ui::icon::IconName::History,
        }
    }
}

pub struct BroquestApp {
    focus_handle: FocusHandle,
    sidebar_collapsed: bool,
    sidebar_tab: SidebarTab,
    collections_panel: Entity<CollectionsPanel>,
    history_panel: Entity<HistoryPanel>,
    open_tabs_panel: Entity<OpenTabsPanel>,
    editor_panel: Entity<EditorPanel>,
    command_palette: Entity<crate::ui::command_palette::CommandPalette>,
    app_menu_bar: Option<Entity<AppMenuBar>>,
    /// The session as last written, to skip writes when nothing changed.
    saved_session: String,
    _subscriptions: Vec<Subscription>,
}

impl BroquestApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        init_menus(cx);

        let collections_panel = cx.new(|cx| CollectionsPanel::new(window, cx));

        // Load collections after creating the panel
        collections_panel.update(cx, |panel, cx| {
            panel.load_collections(cx);
        });

        let history_panel = cx.new(|cx| HistoryPanel::new(window, cx));

        let editor_panel = cx.new(|cx| EditorPanel::new(window, cx));
        let open_tabs_panel = cx.new(|cx| OpenTabsPanel::new(editor_panel.clone(), cx));
        let command_palette =
            cx.new(|cx| crate::ui::command_palette::CommandPalette::new(window, cx));
        let app_menu_bar = (!cfg!(target_os = "macos")).then(|| AppMenuBar::new(cx));

        let mut subscriptions = Vec::new();

        // Set up event handling for CreateNewRequestTab events with window access
        let editor_panel_clone = editor_panel.clone();
        let collections_panel_clone = collections_panel.clone();
        let subscription = cx.subscribe_in(
            &collections_panel,
            window,
            move |_app, _panel, event, window, cx| {
                if let AppEvent::CreateNewRequestTab {
                    request_data,
                    collection_path,
                    group_path,
                } = event
                {
                    tracing::info!(
                        "Received CreateNewRequestTab event for: {}",
                        request_data.name
                    );
                    editor_panel_clone.update(cx, |editor_panel, cx| {
                        editor_panel.create_and_add_request_tab(
                            request_data.clone(),
                            collection_path.to_string(),
                            group_path.as_ref().map(|gp| gp.to_string()),
                            window,
                            cx,
                        );
                    });
                }

                if let AppEvent::CreateNewCollectionTab {
                    collection_data,
                    collection_path,
                } = event
                {
                    tracing::info!(
                        "Received CreateNewCollectionTab event for: {}",
                        collection_data.collection.name
                    );
                    editor_panel_clone.update(cx, |editor_panel, cx| {
                        editor_panel.create_and_add_collection_tab(
                            collection_data.clone(),
                            collection_path.to_string(),
                            window,
                            cx,
                        );
                    });
                }

                if let AppEvent::CreateNewGroupTab {
                    collection_path,
                    group_name,
                } = event
                {
                    tracing::info!(
                        "Received CreateNewGroupTab event for: {:?}",
                        group_name.as_ref().map(|s| s.as_ref())
                    );
                    editor_panel_clone.update(cx, |editor_panel, cx| {
                        editor_panel.create_and_add_group_tab_with_name(
                            collection_path.to_string(),
                            group_name.as_ref().map(|s| s.to_string()),
                            window,
                            cx,
                        );
                    });
                }

                if let AppEvent::CollectionDeleted { collection_path } = event {
                    tracing::info!("Received CollectionDeleted event for: {}", collection_path);
                }

                if let AppEvent::GroupCreated { .. } = event {
                    // Reload collections panel to pick up the new group
                    collections_panel_clone.update(cx, |panel, cx| {
                        panel.load_collections(cx);
                    });
                }

                if let AppEvent::GroupDeleted { .. } = event {
                    // Reload collections panel to remove the deleted group
                    collections_panel_clone.update(cx, |panel, cx| {
                        panel.load_collections(cx);
                    });
                }
            },
        );
        subscriptions.push(subscription);

        // Subscribe to history events from request editors
        let history_panel_for_events = history_panel.clone();
        let history_subscription = cx.subscribe_in(
            &editor_panel,
            window,
            move |_app, _panel, event, _window, cx| {
                if let AppEvent::RequestHistoryRecorded(entry) = event {
                    history_panel_for_events.update(cx, |panel, cx| {
                        panel.add_entry(entry.clone(), cx);
                    });
                }
            },
        );
        subscriptions.push(history_subscription);

        // Subscribe to CollectionManager change events and refresh the panel.
        let manager = CollectionManager::global(cx);
        let collections_panel_updates = collections_panel.clone();
        let collection_subscription = cx.subscribe(
            &manager,
            move |_this, _manager, _event: &CollectionManagerEvent, cx| {
                tracing::debug!("CollectionManager changed");

                // Refresh collections panel when collections change
                collections_panel_updates.update(cx, |panel: &mut CollectionsPanel, cx| {
                    panel.load_collections(cx);
                });
            },
        );

        subscriptions.push(collection_subscription);

        if let Some(update_manager) = UpdateManager::try_global(cx) {
            let update_state = update_manager.state.clone();
            let just_updated = update_manager.updated_from.is_some();
            subscriptions.push(cx.observe(&update_state, |_, _, cx| cx.notify()));
            if just_updated {
                let current = env!("CARGO_PKG_VERSION");
                window.defer(cx, move |window, cx| {
                    window.push_notification(
                        Notification::new()
                            .message(format!("Updated to v{}, click to view changelog", current))
                            .with_type(NotificationType::Success)
                            .on_click(move |_, _, cx| {
                                cx.open_url(&UpdateManager::changelog_url(&format!(
                                    "v{}",
                                    current
                                )));
                            }),
                        cx,
                    );
                });
            }
        }

        // Defer font application so it runs after the theme has been loaded from disk.
        window.defer(cx, |window, cx| {
            crate::settings::apply_font_settings(cx);
            window.refresh();
        });

        if AppSettings::global(cx).settings.general.restore_session {
            Self::restore_session(&collections_panel, &editor_panel, window, cx);
        }

        // Save the session whenever tabs or the sidebar change, so it
        // survives the window closing or the app crashing.
        subscriptions.push(cx.observe(&editor_panel, |this, _, cx| this.save_session(cx)));
        subscriptions.push(cx.observe(&collections_panel, |this, _, cx| this.save_session(cx)));

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        Self {
            focus_handle,
            sidebar_collapsed: false,
            sidebar_tab: SidebarTab::Collections,
            collections_panel,
            history_panel,
            open_tabs_panel,
            editor_panel,
            command_palette,
            app_menu_bar,
            saved_session: String::new(),
            _subscriptions: subscriptions,
        }
    }

    fn restore_session(
        collections_panel: &Entity<CollectionsPanel>,
        editor_panel: &Entity<EditorPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let db = AppDatabase::global(cx).clone();
        let session = match smol::block_on(async move { db.load_state(SESSION_KEY).await }) {
            Ok(Some(json)) => Session::from_json(&json),
            Ok(None) => return,
            Err(error) => {
                tracing::warn!("Failed to load the previous session: {}", error);
                return;
            }
        };

        collections_panel.update(cx, |panel, cx| {
            panel.restore_expanded(&session.expanded, cx);
        });
        editor_panel.update(cx, |panel, cx| {
            panel.restore_remembered_environments(session.environments);
            panel.restore_tabs(&session.tabs, session.active_tab, window, cx);
        });
    }

    /// Rename the active request in the sidebar, showing the sidebar first.
    fn rename_active_request(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editor_panel.read(cx).active_request_editor() else {
            return;
        };
        let editor = editor.read(cx);
        if editor.is_new() {
            window.push_notification(
                (
                    NotificationType::Info,
                    "Save the request first, then it can be renamed.",
                ),
                cx,
            );
            return;
        }
        let collection_path = editor.collection_path().unwrap_or_default().to_string();
        let group_path = editor.group_path().map(str::to_string);
        let name = editor.name().to_string();
        self.sidebar_tab = SidebarTab::Collections;
        self.sidebar_collapsed = false;
        self.collections_panel.update(cx, |panel, cx| {
            panel.rename_request(&collection_path, group_path.as_deref(), &name, window, cx);
        });
        cx.notify();
    }

    /// Run `f` on the active tab's request editor, when the active tab is a
    /// request.
    fn with_active_request(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(
            &mut crate::requests::RequestEditor,
            &mut Context<crate::requests::RequestEditor>,
        ),
    ) {
        if let Some(editor) = self.editor_panel.read(cx).active_request_editor() {
            editor.update(cx, f);
        }
    }

    /// Close the tabs `scope` names around the active tab.
    fn close_tabs(&mut self, scope: CloseScope, window: &mut Window, cx: &mut Context<Self>) {
        self.editor_panel.update(cx, |panel, cx| {
            panel.close_tabs_around_active(scope, window, cx);
        });
    }

    fn save_session(&mut self, cx: &mut Context<Self>) {
        let editor_panel = self.editor_panel.read(cx);
        let (tabs, active_tab) = editor_panel.session_tabs(cx);
        let environments = editor_panel.remembered_environments().clone();
        let expanded = self.collections_panel.read(cx).expanded_ids(cx);
        let json = Session {
            tabs,
            active_tab,
            expanded,
            environments,
        }
        .to_json();
        if json == self.saved_session {
            return;
        }

        // A small upsert, written right away so saves land in order and the
        // last one is not lost when the window closes.
        let db = AppDatabase::global(cx).clone();
        let value = json.clone();
        match smol::block_on(async move { db.save_state(SESSION_KEY, &value).await }) {
            Ok(()) => self.saved_session = json,
            Err(error) => tracing::warn!("Failed to save the session: {}", error),
        }
    }

    #[cfg(feature = "screenshots")]
    pub(crate) fn editor_panel(&self) -> &Entity<EditorPanel> {
        &self.editor_panel
    }

    #[cfg(feature = "screenshots")]
    pub(crate) fn collections_panel(&self) -> &Entity<CollectionsPanel> {
        &self.collections_panel
    }

    fn on_quit(&mut self, _: &Quit, _window: &mut Window, cx: &mut Context<Self>) {
        cx.quit();
    }

    fn on_open_new_collection_tab(
        &mut self,
        _: &OpenNewCollectionTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Create an empty collection and open it in a new tab
        let collection_data = crate::collections::create_empty_collection();
        let collection_path = "".to_string();

        // Directly create the new collection tab
        self.editor_panel.update(cx, |editor_panel, cx| {
            editor_panel.create_and_add_collection_tab(
                collection_data,
                collection_path,
                window,
                cx,
            );
        });
    }

    fn on_new_scratch_request(
        &mut self,
        _: &NewScratchRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let request_data = RequestData {
            name: "New Request".to_string(),
            method: HttpMethod::Get,
            url: String::new(),
            path_params: Vec::new(),
            query_params: Vec::new(),
            headers: Vec::new(),
            body: String::new(),
            auth: AuthType::None,
            pre_request_script: None,
            post_response_script: None,
            vars: Vec::new(),
            script_dialect: Default::default(),
            http_file: None,
            token_scope: String::new(),
        };

        self.editor_panel.update(cx, |editor_panel, cx| {
            editor_panel.create_and_add_request_tab(request_data, String::new(), None, window, cx);
        });
    }

    fn on_open_request_from_palette(
        &mut self,
        action: &OpenRequestFromPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let collection_path = action.collection_path.to_string();
        let request_name = action.request_name.to_string();

        let request_data = {
            let manager = CollectionManager::global(cx);
            let found = manager
                .read(cx)
                .get_collection_by_path(&collection_path)
                .map(|collection| {
                    let direct = collection
                        .requests
                        .values()
                        .find(|r| r.name == request_name)
                        .cloned()
                        .map(|r| (r, None));

                    direct.or_else(|| {
                        collection.groups.values().find_map(|g| {
                            g.requests
                                .values()
                                .find(|r| r.name == request_name)
                                .cloned()
                                .map(|r| (r, Some(g.path.clone())))
                        })
                    })
                });

            let Some(request_data) = found else {
                window.push_notification(
                    (
                        NotificationType::Warning,
                        SharedString::from(format!("Collection not found: {}", collection_path)),
                    ),
                    cx,
                );
                return;
            };
            request_data
        };

        let Some((request_data, group_path)) = request_data else {
            window.push_notification(
                (
                    NotificationType::Warning,
                    SharedString::from(format!("Request not found: {}", request_name)),
                ),
                cx,
            );
            return;
        };

        self.editor_panel.update(cx, |editor_panel, cx| {
            editor_panel.create_and_add_request_tab(
                request_data,
                collection_path,
                group_path,
                window,
                cx,
            );
        });
    }

    fn on_open_collection_dialog(
        &mut self,
        _: &OpenCollection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select collection directory".into()),
        });

        cx.spawn_in(window, async move |this, window| {
            if let Some(path) = path.await.ok()?.ok()?
                && let Some(dir_path) = path.first()
                && let Some(dir_str) = dir_path.to_str()
            {
                let dir_str = dir_str.to_owned();

                // Detect the collection format: prefer OpenCollection
                // (opencollection.yml) when present, otherwise the native
                // collection.toml.
                let dir_path = std::path::PathBuf::from(&dir_str);
                let is_opencollection =
                    crate::collections::find_opencollection_file(&dir_path).is_some();
                let has_toml = dir_path.join("collection.toml").exists();
                let is_http = !is_opencollection
                    && !has_toml
                    && crate::collections::is_http_collection(&dir_path);

                if is_opencollection || has_toml || is_http {
                    let _ = window
                        .update(|window, cx| {
                            // Load the collection with CollectionManager
                            let manager = CollectionManager::global(cx);
                            let collection = manager.update(cx, |collection_manager, cx| {
                                let load_result = if is_opencollection {
                                    collection_manager.load_opencollection_dir(&dir_path, cx)
                                } else if is_http {
                                    collection_manager.load_http_dir(&dir_path, cx)
                                } else {
                                    collection_manager.load_collection_toml(&dir_path, cx)
                                };
                                match load_result {
                                    Ok(col) => {
                                        window.push_notification(
                                            (
                                                NotificationType::Success,
                                                SharedString::from(format!(
                                                    "Opened {}",
                                                    col.collection.name.clone()
                                                )),
                                            ),
                                            cx,
                                        );

                                        Some(col)
                                    }
                                    Err(e) => {
                                        window.push_notification(
                                            (
                                                NotificationType::Error,
                                                SharedString::from(format!(
                                                    "Failed to load collection: {e}"
                                                )),
                                            ),
                                            cx,
                                        );

                                        tracing::error!(
                                            "Failed to load collection from {}: {}",
                                            dir_str,
                                            e
                                        );

                                        None
                                    }
                                }
                            });

                            // Show the opened collection in the sidebar.
                            if collection.is_some() {
                                this.update(cx, |app, cx| {
                                    app.sidebar_tab = SidebarTab::Collections;
                                    app.sidebar_collapsed = false;
                                    app.collections_panel.update(cx, |panel, cx| {
                                        panel.reveal_collection(&dir_str, cx);
                                    });
                                    cx.notify();
                                })
                                .log_err()
                                .ok();
                            }

                            // Save the collection to the database and get its ID
                            if let Some(collection) = collection {
                                let app_database = AppDatabase::global(cx).clone();
                                let format = if is_opencollection {
                                    crate::collections::CollectionFormat::OpenCollection
                                } else if is_http {
                                    crate::collections::CollectionFormat::Http
                                } else {
                                    crate::collections::CollectionFormat::Broquest
                                };

                                cx.spawn(async move |_| {
                                    app_database
                                        .save_collection(&CollectionData {
                                            id: None,
                                            name: collection.collection.name.clone(),
                                            path: dir_str.to_string(),
                                            position: 1,
                                            format: format.as_db_str().to_string(),
                                            default_environment: None,
                                            require_environment: false,
                                            created_at: chrono::Utc::now(),
                                            updated_at: chrono::Utc::now(),
                                        })
                                        .await
                                })
                                .detach();
                            }
                        })
                        .log_err()
                        .ok();
                } else {
                    let _ = window
                        .update(|window, cx| {
                            window.push_notification(
                                "No collection.toml, opencollection.yml or .http files found in this folder",
                                cx,
                            );
                        })
                        .log_err()
                        .ok();
                }
            }
            Some(())
        })
        .detach();
    }

    fn on_switch_theme(
        &mut self,
        switch: &SwitchTheme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let theme_name = switch.0.clone();
        if let Some(theme_config) = ThemeRegistry::global(cx).themes().get(&theme_name).cloned() {
            crate::settings::apply_theme_config(&theme_config, cx);
        }

        let app_database = AppDatabase::global(cx).clone();
        cx.spawn(async move |_, _| {
            app_database
                .save_user_settings(&UserSetting {
                    theme: theme_name.to_string(),
                })
                .await
                .ok();
        })
        .detach();

        window.refresh();
    }

    fn on_settings(&mut self, _: &OpenSettings, window: &mut Window, cx: &mut Context<Self>) {
        self.editor_panel.update(cx, |editor_panel, cx| {
            editor_panel.add_settings_tab(window, cx);
        });
    }

    fn on_toggle_command_palette(
        &mut self,
        _: &ToggleCommandPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let context = self.editor_panel.read(cx).palette_context(cx);
        self.command_palette.update(cx, |palette, cx| {
            palette.toggle(context, window, cx);
        });
    }

    fn render_palette_trigger(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let shortcut = Kbd::binding_for_action(&ToggleCommandPalette, None, window);
        div()
            .id("palette-trigger")
            .flex()
            .items_center()
            .justify_between()
            .gap_8()
            .h(PALETTE_TRIGGER_HEIGHT)
            .w(px(420.))
            .mt(px(2.))
            .px_3()
            .rounded_md()
            .bg(cx.theme().input_background())
            .border_1()
            .border_color(cx.theme().border)
            .text_color(cx.theme().muted_foreground)
            .text_sm()
            .cursor_pointer()
            .hover(|this| this.border_color(cx.theme().accent_foreground))
            .on_click(cx.listener(|_, _, window, cx| {
                window.dispatch_action(Box::new(ToggleCommandPalette), cx);
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(crate::ui::icon::IconName::Search).size(px(14.)))
                    .child("Search commands..."),
            )
            .when_some(shortcut, |this, kbd| this.child(kbd))
    }

    /// The icon rail on the left edge of the sidebar: one button per
    /// [`SidebarTab`] at the top and a settings shortcut pinned to the bottom.
    /// It sits outside the resizable group so that collapsing the sidebar
    /// leaves the rail in place without disturbing the panel's stored width.
    fn render_sidebar_rail(&self, cx: &Context<Self>) -> impl IntoElement {
        let collapsed = self.sidebar_collapsed;
        // The rail is the activity bar, so its resting icons take the inactive
        // tab colour (overlay0 in Catppuccin, what VS Code uses for
        // `activityBar.inactiveForeground`) rather than `muted_foreground`,
        // which is tuned for secondary text and reads far too bright on icons.
        let inactive = cx.theme().tab_foreground;
        let active = cx.theme().foreground;
        v_flex()
            .flex_none()
            .w(SIDEBAR_RAIL_WIDTH)
            .h_full()
            .items_center()
            .py(PANEL_GAP)
            .gap_1()
            // The rail supplies the whole gap to whichever card follows it,
            // mirroring the shell's inset on its left, so the icons sit
            // centred between the window edge and the card border.
            .mr(PANEL_GAP)
            .children(SidebarTab::ALL.into_iter().enumerate().map(|(ix, tab)| {
                let is_active = !collapsed && tab == self.sidebar_tab;
                Button::new(("sidebar-rail", ix))
                    .ghost()
                    // `Button::icon` scales the icon from the button size, and
                    // a child-bearing button only derives padding from
                    // `Sizable::size`, so the box is sized explicitly to get a
                    // 24px glyph in a 36px hit target.
                    .w(px(36.))
                    .h(px(36.))
                    .px_0()
                    .justify_center()
                    .child(Icon::new(tab.icon()).size_6().text_color(if is_active {
                        active
                    } else {
                        inactive
                    }))
                    .tooltip(tab.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_sidebar_tab(tab, cx);
                    }))
            }))
            .child(div().flex_1())
            .child(
                Button::new("sidebar-rail-settings")
                    .ghost()
                    .w(px(36.))
                    .h(px(36.))
                    .px_0()
                    .justify_center()
                    .child(
                        Icon::new(crate::ui::icon::IconName::Settings)
                            .size_6()
                            .text_color(inactive),
                    )
                    .tooltip("Settings")
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(OpenSettings), cx);
                    }),
            )
    }

    /// Rail click: switch to `tab` and make sure the sidebar is open, or
    /// collapse it when the already visible section is clicked again.
    fn select_sidebar_tab(&mut self, tab: SidebarTab, cx: &mut Context<Self>) {
        if tab == self.sidebar_tab && !self.sidebar_collapsed {
            self.sidebar_collapsed = true;
        } else {
            self.sidebar_tab = tab;
            self.sidebar_collapsed = false;
            // History is loaded lazily the first time the tab is opened.
            if tab == SidebarTab::History && !self.history_panel.read(cx).loaded {
                self.history_panel.update(cx, |panel, cx| {
                    panel.load_history(cx);
                });
            }
        }
        cx.notify();
    }

    /// Sidebar show/hide toggle. Lives in the title bar next to the window
    /// controls, matching the reference design.
    fn render_sidebar_toggle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("toggle-sidebar")
            .ghost()
            .small()
            .icon(if self.sidebar_collapsed {
                Icon::new(crate::ui::icon::IconName::PanelLeftOpen).size_4()
            } else {
                Icon::new(crate::ui::icon::IconName::PanelLeftClose).size_4()
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.sidebar_collapsed = !this.sidebar_collapsed;
                cx.notify();
            }))
    }

    /// Offers a newer release: "Update" downloads it, then "Restart" swaps the
    /// executable and relaunches.
    fn render_update_button(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let state = UpdateManager::try_global(cx)?.state.read(cx).clone();
        let button = Button::new("update").outline().small();
        match state {
            UpdateState::UpToDate => None,
            UpdateState::Available(version) => Some(
                button
                    .label("Update")
                    .tooltip(format!("Download Broquest {version}"))
                    .on_click(|_, window, cx| {
                        let download = UpdateManager::download_update(cx);
                        window
                            .spawn(cx, async move |cx| {
                                let Err(error) = download.await else {
                                    return;
                                };
                                tracing::error!("Failed to download update: {error:#}");
                                cx.update(|window, cx| {
                                    window.push_notification(
                                        (
                                            NotificationType::Error,
                                            SharedString::from(format!(
                                                "Failed to download update: {error:#}"
                                            )),
                                        ),
                                        cx,
                                    );
                                })
                                .log_err()
                                .ok();
                            })
                            .detach();
                    }),
            ),
            UpdateState::Manual(version) => Some(
                button
                    .label("Update")
                    .tooltip(format!("Open the Broquest {version} release page"))
                    .on_click(move |_, _, cx| {
                        cx.open_url(&UpdateManager::changelog_url(&format!("v{version}")));
                    }),
            ),
            UpdateState::Downloading(_) => Some(button.label("Downloading").loading(true)),
            UpdateState::Ready(version) => Some(
                button
                    .label("Restart")
                    .tooltip(format!("Restart to update to Broquest {version}"))
                    .on_click(|_, window, cx| {
                        if let Err(error) = UpdateManager::apply_pending_update(cx) {
                            tracing::error!("Failed to apply update: {error:#}");
                            window.push_notification(
                                (
                                    NotificationType::Error,
                                    SharedString::from(format!(
                                        "Failed to apply update: {error:#}"
                                    )),
                                ),
                                cx,
                            );
                        }
                    }),
            ),
        }
    }
}

impl EventEmitter<AppEvent> for BroquestApp {}

impl Focusable for BroquestApp {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for BroquestApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let logo_height = if cfg!(target_os = "macos") {
            PALETTE_TRIGGER_HEIGHT
        } else {
            px(32.)
        };

        div()
            .track_focus(&self.focus_handle)
            .key_context("BroquestApp")
            .flex()
            .flex_col()
            .on_action(cx.listener(Self::on_quit))
            .on_action(cx.listener(Self::on_open_new_collection_tab))
            .on_action(cx.listener(Self::on_open_collection_dialog))
            .on_action(cx.listener(Self::on_switch_theme))
            .on_action(cx.listener(Self::on_settings))
            .on_action(cx.listener(Self::on_toggle_command_palette))
            .on_action(cx.listener(Self::on_open_request_from_palette))
            .on_action(cx.listener(Self::on_new_scratch_request))
            .on_action(cx.listener(|this, _: &crate::requests::Send, window, cx| {
                this.editor_panel.update(cx, |panel, cx| {
                    panel.send_active_request(window, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &crate::requests::Save, window, cx| {
                this.editor_panel.update(cx, |panel, cx| {
                    panel.save_active_request(window, cx);
                });
            }))
            // The request editor handles these itself when it has focus. They
            // reach here from elsewhere, such as the command palette after it
            // gives focus back to the sidebar, and go to the active request.
            .on_action(
                cx.listener(|this, _: &crate::requests::CopyResponse, window, cx| {
                    this.with_active_request(cx, |editor, cx| editor.copy_response(window, cx));
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::requests::FormatBody, window, cx| {
                    this.with_active_request(cx, |editor, cx| editor.format_body(window, cx));
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::requests::FilterResponse, window, cx| {
                    this.with_active_request(cx, |editor, cx| {
                        editor.focus_response_filter(window, cx)
                    });
                }),
            )
            // F2 outside the sidebar renames the active request there. In the
            // sidebar, the sidebar renames its selection itself.
            .on_action(
                cx.listener(|this, _: &crate::collections::RenameItem, window, cx| {
                    this.rename_active_request(window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                this.editor_panel.update(cx, |panel, cx| {
                    panel.close_active_tab(window, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &CloseOtherTabs, window, cx| {
                this.close_tabs(CloseScope::Others, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseTabsToTheLeft, window, cx| {
                this.close_tabs(CloseScope::Left, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseTabsToTheRight, window, cx| {
                this.close_tabs(CloseScope::Right, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseAllTabs, window, cx| {
                this.close_tabs(CloseScope::All, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NextTab, _, cx| {
                this.editor_panel.update(cx, |panel, cx| {
                    panel.select_next_tab(cx);
                });
            }))
            .on_action(cx.listener(|this, _: &PrevTab, _, cx| {
                this.editor_panel.update(cx, |panel, cx| {
                    panel.select_prev_tab(cx);
                });
            }))
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            // Title bar
            .child(
                TitleBar::new().child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .w_full()
                        .when(cfg!(target_os = "macos"), |this| this.pr(PANEL_GAP))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_4()
                                .child(
                                    svg()
                                        .h(logo_height)
                                        .w(logo_height * LOGO_ASPECT_RATIO)
                                        // Optically centre the wordmark, which
                                        // sits high in its own viewBox.
                                        .mt(px(2.))
                                        .text_color(window.text_style().color)
                                        .path("img/broquest.svg"),
                                )
                                .children(self.app_menu_bar.clone()),
                        )
                        .child(self.render_palette_trigger(window, cx))
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .children(self.render_update_button(cx))
                                .child(self.render_sidebar_toggle(cx)),
                        ),
                ),
            )
            // Main content area
            .child(
                div()
                    .flex()
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .overflow_hidden()
                    // Inset the cards from the window edges. The top inset is
                    // kept minimal so the cards sit close under the title bar.
                    .px(PANEL_GAP)
                    .pb(PANEL_GAP)
                    .pt(px(1.))
                    .child(self.render_sidebar_rail(cx))
                    .child(
                        // Left side: the sidebar body next to the rail,
                        // resizable against the main panel. The group keeps
                        // its own window-keyed state, so the chosen width
                        // survives collapsing and re-opening the sidebar.
                        div().flex_1().min_w_0().h_full().child(
                            h_resizable("main-layout")
                                // The cards draw their own borders, so the handle
                                // only needs to stay draggable - see the vendored
                                // `ui::resizable`.
                                .invisible_handles()
                                .child(
                                    resizable_panel()
                                        .visible(!self.sidebar_collapsed)
                                        .size(px(256.))
                                        .size_range(px(180.)..px(600.))
                                        .flex_none()
                                        .child(
                                            div().size_full().pr(PANEL_GAP / 2.).child(
                                                v_flex()
                                                    .size_full()
                                                    .overflow_hidden()
                                                    .bg(cx.theme().sidebar)
                                                    .rounded(PANEL_RADIUS)
                                                    .border_1()
                                                    .border_color(cx.theme().border)
                                                    .child(match self.sidebar_tab {
                                                        SidebarTab::Collections => {
                                                            div().flex_1().min_h_0().pt_2().child(
                                                                self.collections_panel.clone(),
                                                            )
                                                        }
                                                        SidebarTab::OpenTabs => div()
                                                            .flex_1()
                                                            .min_h_0()
                                                            .pt_2()
                                                            .child(self.open_tabs_panel.clone()),
                                                        SidebarTab::History => div()
                                                            .flex_1()
                                                            .min_h_0()
                                                            .pt_2()
                                                            .child(self.history_panel.clone()),
                                                    }),
                                            ),
                                        ),
                                )
                                // Main panel
                                .child(
                                    resizable_panel().child(
                                        div()
                                            .size_full()
                                            // The other half of the gap comes from
                                            // the sidebar body. While collapsed
                                            // the rail's margin is the whole gap.
                                            .when(!self.sidebar_collapsed, |this| {
                                                this.pl(PANEL_GAP / 2.)
                                            })
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_1()
                                                    // Allow this flex item to shrink below its content
                                                    // width; without it the panel grows to fit the widest
                                                    // tab/content and the tab bar never overflows to scroll.
                                                    .min_w_0()
                                                    .h_full()
                                                    .overflow_hidden()
                                                    // The shell is the darkest surface (crust); this
                                                    // card holds the editor, so it takes the content
                                                    // surface the active tab is painted with.
                                                    .bg(cx.theme().tab_active)
                                                    .rounded(PANEL_RADIUS)
                                                    .border_1()
                                                    .border_color(cx.theme().border)
                                                    .child(self.editor_panel.clone()),
                                            ),
                                    ),
                                ),
                        ),
                    ),
            )
            .child(self.command_palette.clone())
    }
}

/// Width over height of `img/broquest.svg`
const LOGO_ASPECT_RATIO: f32 = 4.75;

const PALETTE_TRIGGER_HEIGHT: gpui::Pixels = px(26.);

/// Bind the app's keys and install its menus. Called once at startup.
fn init_menus(cx: &mut App) {
    // User-customizable shortcuts, resolved from settings (defaults overlaid
    // with any user overrides).
    let settings = AppSettings::global(cx).settings.clone();
    cx.bind_keys(crate::keybindings::customizable_key_bindings(&settings, cx));

    // Quit is platform-fixed and not user-configurable.
    cx.bind_keys([
        #[cfg(target_os = "macos")]
        gpui::KeyBinding::new("cmd-q", Quit, None),
        #[cfg(not(target_os = "macos"))]
        gpui::KeyBinding::new("alt-f4", Quit, None),
    ]);

    cx.set_menus(build_menu());

    if !cfg!(target_os = "macos") {
        let menu = build_menu().into_iter().map(|menu| menu.owned()).collect();
        GlobalState::global_mut(cx).set_app_menus(menu);
    }
}

fn build_menu() -> Vec<Menu> {
    // macOS always shows the first menu as the application menu, titled with
    // the app's name, and that is where Settings and Quit belong there.
    let mut file_items = vec![
        MenuItem::action("New Collection", OpenNewCollectionTab),
        MenuItem::action("Open Collection", OpenCollection),
    ];
    let mut menus = Vec::new();
    if cfg!(target_os = "macos") {
        menus.push(Menu {
            name: "Broquest".into(),
            items: vec![
                MenuItem::action("Settings…", OpenSettings),
                MenuItem::separator(),
                MenuItem::action("Quit Broquest", Quit),
            ],
            disabled: false,
        });
    } else {
        file_items.extend([
            MenuItem::separator(),
            MenuItem::action("Settings", OpenSettings),
            MenuItem::separator(),
            MenuItem::action("Quit", Quit),
        ]);
    }
    menus.extend([
        Menu {
            name: "File".into(),
            items: file_items,
            disabled: false,
        },
        Menu {
            name: "Edit".into(),
            items: vec![
                MenuItem::action("Undo", gpui_kit::component::input::Undo),
                MenuItem::action("Redo", gpui_kit::component::input::Redo),
                MenuItem::separator(),
                MenuItem::action("Cut", gpui_kit::component::input::Cut),
                MenuItem::action("Copy", gpui_kit::component::input::Copy),
                MenuItem::action("Paste", gpui_kit::component::input::Paste),
                MenuItem::separator(),
                MenuItem::action("Select All", gpui_kit::component::input::SelectAll),
            ],
            disabled: false,
        },
    ]);
    menus
}

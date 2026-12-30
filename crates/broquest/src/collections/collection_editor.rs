use crate::ui::resizable::{ResizableState, h_resizable, resizable_panel};
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, SharedString, Subscription, Window,
    actions, div, prelude::*, px,
};
use gpui_kit::component::{
    ActiveTheme, Icon, IndexPath, Sizable as _, StyledExt, WindowExt,
    button::{Button, ButtonVariants as _},
    dialog::{DialogClose, DialogFooter},
    h_flex,
    input::{Editor, EditorState, Input, InputEvent, InputState},
    kbd::Kbd,
    notification::NotificationType,
    scroll::ScrollableElement,
    select::{Select, SelectItem, SelectState},
    switch::Switch,
    tab::{Tab, TabBar},
    text, v_flex,
};

use std::path::{Path, PathBuf};

use super::bruno::{BrunoImport, bruno_collection_name, import_bruno_collection, is_empty_dir};
use super::manager::{
    CollectionManager, CollectionManagerEvent, EnvironmentSettings, sanitize_name,
};
use super::openapi::OpenAPIImporter;
use super::types::{CollectionMeta, CollectionToml};

use crate::{
    app_database::{AppDatabase, CollectionData},
    domain::AuthType,
    environments::EnvironmentEditor,
    requests::{AuthEditor, AuthEditorEvent, oauth2_token},
    result_ext::ResultExt,
    ui::icon::IconName,
};

/// The key context of the collection editor, where its shortcuts apply.
pub(crate) const CONTEXT: &str = "collection_editor";

/// What to import into a newly-created collection.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ImportKind {
    None,
    OpenApi,
    Wsdl,
    Bruno,
}

impl ImportKind {
    fn all() -> Vec<ImportKind> {
        vec![
            ImportKind::None,
            ImportKind::OpenApi,
            ImportKind::Wsdl,
            ImportKind::Bruno,
        ]
    }

    fn label(&self) -> &'static str {
        match self {
            ImportKind::None => "No import",
            ImportKind::OpenApi => "OpenAPI",
            ImportKind::Wsdl => "WSDL / SOAP",
            ImportKind::Bruno => "Bruno",
        }
    }
}

impl SelectItem for ImportKind {
    type Value = ImportKind;

    fn title(&self) -> SharedString {
        self.label().into()
    }

    fn value(&self) -> &Self::Value {
        self
    }
}

actions!(collection_editor, [Save, ToggleDocsEdit]);

/// Keep the collection and its environment settings for the next start.
fn remember_collection(
    name: String,
    path: String,
    format: super::CollectionFormat,
    settings: EnvironmentSettings,
    cx: &mut App,
) {
    let app_database = AppDatabase::global(cx).clone();
    cx.spawn(async move |_| {
        app_database
            .save_collection(&CollectionData {
                id: None,
                name,
                path: path.clone(),
                position: 2,
                format: format.as_db_str().to_string(),
                default_environment: None,
                require_environment: false,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            })
            .await
            .log_err()?;
        // The row exists now, also for a new collection.
        app_database
            .save_environment_settings(
                &path,
                settings.default_environment.as_deref(),
                settings.require_environment,
            )
            .await
            .log_err()
    })
    .detach();
}

fn notify_bruno_error(error: &anyhow::Error, window: &mut Window, cx: &mut App) {
    tracing::error!("Failed to import the Bruno collection: {error:#}");
    window.push_notification(
        (
            NotificationType::Error,
            SharedString::from(format!("Failed to import the Bruno collection: {error:#}")),
        ),
        cx,
    );
}

/// List what a Bruno import could not take over.
fn show_import_warnings(warnings: Vec<String>, window: &mut Window, cx: &mut App) {
    let warnings: Vec<SharedString> = warnings.into_iter().map(Into::into).collect();
    window.open_dialog(cx, move |dialog, _, cx| {
        dialog
            .title("Imported with some changes")
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child("Broquest could not take over everything from Bruno:"),
            )
            .child(
                v_flex()
                    .id("import-warnings")
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .gap_2()
                    .text_sm()
                    .children(warnings.iter().map(|warning| div().child(warning.clone()))),
            )
            .footer(
                DialogFooter::new().child(
                    DialogClose::new().child(
                        Button::new("import-warnings-close")
                            .primary()
                            .label("Close"),
                    ),
                ),
            )
    });
}

pub struct CollectionEditor {
    active_tab: usize,
    collection_data: CollectionToml,
    collection_path: String,
    environment_editor: Entity<EnvironmentEditor>,
    auth_editor: Entity<AuthEditor>,
    name_input: Entity<InputState>,
    path_input: Entity<InputState>,
    /// Editable collection-level variables (`CollectionMeta.vars`).
    vars_editor: Entity<crate::requests::KeyValueEditor>,
    /// Read-only runtime variable inspector for this collection.
    vars_view: Entity<super::VarsView>,
    /// Markdown docs editor (code editor mode).
    docs_input: Entity<EditorState>,
    /// Whether the docs pane shows the editor (true) or the rendered preview.
    docs_editing: bool,
    /// Split state between the collection form and the docs pane.
    docs_split_state: Entity<ResizableState>,
    focus_handle: FocusHandle,
    // Import: pick a spec format to import from (or None).
    import_select: Entity<SelectState<Vec<ImportKind>>>,
    openapi_spec_input: Entity<InputState>,
    openapi_spec_path: Option<String>,
    /// Make every request from the OpenAPI import inherit the collection's
    /// auth, ignoring the spec's per operation security.
    openapi_inherit_all: bool,
    wsdl_spec_input: Entity<InputState>,
    /// The folder of the Bruno collection to import.
    bruno_folder_input: Entity<InputState>,
    // Save this collection in Bruno's OpenCollection (YAML) format instead of
    // broquest's native TOML.
    use_opencollection: bool,
    /// Hide "No environment" on this collection's request tabs.
    require_environment: bool,
    _subscriptions: Vec<Subscription>,
}

impl CollectionEditor {
    fn on_toggle_docs_edit(
        &mut self,
        _: &ToggleDocsEdit,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.docs_editing = !self.docs_editing;
        cx.notify();
    }

    /// Get Token and Clear Token, for the token requests that inherit this
    /// collection's auth get with its default environment.
    fn on_oauth2_token_button(
        &mut self,
        event: &AuthEditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if *event == AuthEditorEvent::AuthChanged {
            return;
        }
        let AuthType::OAuth2(oauth) = self.auth_editor.read(cx).get_auth(cx) else {
            return;
        };
        let path = self.collection_path.clone();
        let environment = CollectionManager::global(cx)
            .read(cx)
            .get_collection_by_path(&path)
            .and_then(|info| {
                let name = info.data.default_environment.as_deref()?;
                info.toml
                    .environments
                    .iter()
                    .find(|e| e.name == name)
                    .cloned()
            });
        let mut vars = oauth2_token::auth_variables(Some(&path), environment.as_ref(), cx);
        // The variables as edited here, not yet saved.
        vars.collection = self
            .vars_editor
            .read(cx)
            .get_pairs(cx)
            .into_iter()
            .filter(|v| v.enabled && !v.key.is_empty())
            .map(|v| (v.key, v.value))
            .collect();
        let scope =
            oauth2_token::token_scope(Some(&path), environment.as_ref().map(|e| e.name.as_str()));
        if *event == AuthEditorEvent::GetToken {
            oauth2_token::get_token(self.auth_editor.clone(), oauth, vars, scope, window, cx);
        } else {
            oauth2_token::clear_token(&self.auth_editor, oauth, vars, &scope, cx);
        }
    }

    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        collection_data: CollectionToml,
        collection_path: String,
    ) -> Self {
        let collection_name = collection_data.collection.name.clone();
        let environments_count = collection_data.environments.len();
        let collection_path_for_log = collection_path.clone();
        let collection_path_for_lookup = collection_path.clone();

        let environment_editor =
            cx.new(|cx| EnvironmentEditor::new(window, cx, &collection_data.collection.name));

        let collection_auth = collection_data.collection.auth.clone();
        let auth_editor = cx.new(|cx| {
            let mut editor = AuthEditor::new_without_inherit(window, cx);
            if let Some(auth) = &collection_auth {
                editor.set_auth(auth, window, cx);
            }
            editor
        });

        let name_input = cx
            .new(|cx| InputState::new(window, cx).default_value(&collection_data.collection.name));

        let path_input = cx.new(|cx| InputState::new(window, cx).default_value(&collection_path));

        let openapi_spec_input = cx.new(|cx| InputState::new(window, cx));
        let wsdl_spec_input = cx.new(|cx| InputState::new(window, cx));
        let bruno_folder_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Folder with a bruno.json"));
        // Bruno collections are converted into a new collection.
        let mut import_kinds = ImportKind::all();
        if !collection_path.is_empty() {
            import_kinds.retain(|kind| *kind != ImportKind::Bruno);
        }
        let import_select = cx.new(|cx| {
            SelectState::new(import_kinds, Some(IndexPath::default().row(0)), window, cx)
        });

        // Collection vars editor (editable key/value list) + read-only runtime
        // vars view, both scoped to this collection.
        let vars_editor = cx.new(|cx| {
            crate::requests::KeyValueEditor::new(
                crate::requests::KeyValueConfig::new(
                    "collection-vars",
                    "Variable name",
                    "Variable value",
                ),
                window,
                cx,
            )
        });
        let vars_view = cx.new(|cx| {
            let mut view = super::VarsView::new(cx);
            view.set_collection(
                if collection_path.is_empty() {
                    None
                } else {
                    Some(collection_path.clone())
                },
                cx,
            );
            view
        });

        // Markdown docs editor, seeded from the collection's docs.
        let docs_seed = collection_data.collection.docs.clone().unwrap_or_default();
        let docs_input = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("markdown")
                .placeholder("Write collection docs in Markdown...")
                .default_value(docs_seed)
        });
        let docs_split_state = cx.new(|_cx| ResizableState::default());

        // Keep the environment editor fresh when this collection's environments
        // change elsewhere (another tab, a script writing back dirty vars, etc.).
        let manager = CollectionManager::global(cx);
        let sub_path = collection_path_for_lookup.clone();
        let manager_subscription = cx.subscribe_in(
            &manager,
            window,
            move |this, _manager, event: &CollectionManagerEvent, window, cx| {
                if let CollectionManagerEvent::EnvironmentsChanged { collection_path } = event
                    && collection_path.as_ref() == sub_path
                {
                    this.reload_environments(&sub_path, window, cx);
                }
            },
        );

        let auth_subscription = cx.subscribe_in(
            &auth_editor,
            window,
            |this, _editor, event: &AuthEditorEvent, window, cx| {
                this.on_oauth2_token_button(event, window, cx);
            },
        );

        let mut editor = Self {
            active_tab: 0, // Collection tab
            collection_data,
            collection_path,
            environment_editor,
            auth_editor,
            name_input,
            path_input,
            vars_editor,
            vars_view,
            docs_input,
            docs_editing: false,
            docs_split_state,
            focus_handle: cx.focus_handle(),
            import_select,
            openapi_spec_input,
            openapi_spec_path: None,
            openapi_inherit_all: false,
            wsdl_spec_input,
            bruno_folder_input,
            use_opencollection: false,
            require_environment: false,
            _subscriptions: vec![manager_subscription, auth_subscription],
        };

        // Load initial environments data from CollectionManager
        tracing::info!(
            "CollectionEditor::new called with collection_path: '{}', collection_name: '{}', environments_count: {}",
            collection_path_for_log,
            collection_name,
            environments_count
        );

        // Always load from CollectionManager cache since we're using path-based approach.
        // Extract all needed data up front so the immutable borrow of `cx` ends
        // before we mutate the editor below.
        let (environments, collection_vars, environment_settings) = {
            let collection_manager = CollectionManager::global(cx);
            let collection_manager = collection_manager.read(cx);
            let envs = collection_manager.get_collection_environments(&collection_path_for_lookup);
            let vars = collection_manager
                .get_collection_by_path(&collection_path_for_lookup)
                .map(|info| info.toml.collection.vars.clone())
                .unwrap_or_default();
            let settings = collection_manager.environment_settings(&collection_path_for_lookup);
            (envs, vars, settings)
        };
        editor.require_environment = environment_settings.require_environment;

        if let Some(environments) = &environments {
            tracing::info!(
                "Found {} environments for collection '{}': {:?}",
                environments.len(),
                collection_name,
                environments.iter().map(|e| &e.name).collect::<Vec<_>>()
            );
            editor.environment_editor.update(cx, |env_editor, cx| {
                env_editor.load_environments(
                    environments,
                    environment_settings.default_environment.as_deref(),
                    window,
                    cx,
                );
            });
        } else {
            tracing::warn!(
                "No environments found for collection '{}' (path: {})",
                collection_name,
                collection_path_for_log
            );
        }

        // Seed the vars editor with any existing collection-level variables.
        editor.vars_editor.update(cx, |vars_editor, cx| {
            vars_editor.set_pairs(&collection_vars, window, cx);
        });

        editor
    }

    pub fn get_collection_data_for_save(&self, cx: &App) -> CollectionToml {
        let name = self.name_input.read(cx).value().to_string();
        let version = self.collection_data.collection.version.clone();
        let collection_type = self.collection_data.collection.collection_type.clone();
        let docs_text = self.docs_input.read(cx).value().to_string();
        let docs = if docs_text.trim().is_empty() {
            None
        } else {
            Some(docs_text)
        };
        let ignore = self.collection_data.collection.ignore.clone();

        let auth = match self.auth_editor.read(cx).get_auth(cx) {
            AuthType::None => None,
            auth => Some(auth),
        };

        // Get environments from the environment editor
        let environments = self
            .environment_editor
            .read(cx)
            .get_environments_for_save(cx);

        CollectionToml {
            collection: CollectionMeta {
                name,
                version,
                collection_type,
                docs,
                ignore,
                auth,
                vars: self.vars_editor.read(cx).get_pairs(cx),
            },
            environments,
        }
    }

    pub fn save_secrets(&self, cx: &App) -> Result<(), Box<dyn std::error::Error>> {
        let collection_name = self.name_input.read(cx).value().to_string();
        self.environment_editor
            .read(cx)
            .save_secrets(&collection_name, cx)
    }

    fn reload_environments(
        &mut self,
        collection_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let manager = CollectionManager::global(cx);
        let manager = manager.read(cx);
        let environments = manager.get_collection_environments(collection_path);
        let settings = manager.environment_settings(collection_path);
        self.require_environment = settings.require_environment;
        if let Some(environments) = environments {
            self.environment_editor.update(cx, |env_editor, cx| {
                env_editor.load_environments(
                    &environments,
                    settings.default_environment.as_deref(),
                    window,
                    cx,
                );
            });
        }
        cx.notify();
    }

    /// Show the Environments tab with the environment named `name`, its
    /// secrets filled in from `secrets`.
    #[cfg(feature = "screenshots")]
    pub(crate) fn show_environment(
        &mut self,
        name: &str,
        secrets: &[(&str, &str)],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_active_tab(1, cx);
        self.environment_editor.update(cx, |editor, cx| {
            editor.show_environment(name, secrets, window, cx);
        });
    }

    fn set_active_tab(&mut self, tab_index: usize, cx: &mut Context<Self>) {
        self.active_tab = tab_index;
        cx.notify();
    }

    /// The currently-selected import source.
    fn selected_import(&self, cx: &App) -> ImportKind {
        self.import_select
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or(ImportKind::None)
    }

    /// The left-hand form: name, path, import toggles, OpenCollection switch.
    /// The format of the collection being edited, when it already exists.
    fn existing_format(&self, cx: &App) -> Option<super::CollectionFormat> {
        CollectionManager::global(cx)
            .read(cx)
            .get_collection_by_path(&self.collection_path)
            .map(|info| info.format)
    }

    fn render_collection_form(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let import_kind = self.selected_import(cx);
        let label_color = cx.theme().muted_foreground;

        v_flex()
            .gap_3()
            .p_3()
            .child(
                // Collection name input
                v_flex().gap_2().children([
                    div()
                        .text_sm()
                        .font_medium()
                        .text_color(label_color)
                        .child("Name"),
                    div().child(Input::new(&self.name_input)),
                ]),
            )
            .child(
                // Import section: a single dropdown (No import / OpenAPI /
                // WSDL / Bruno) with the relevant input shown below the selection.
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_medium()
                            .text_color(label_color)
                            .child("Import from"),
                    )
                    .child(
                        div()
                            .w_full()
                            .child(Select::new(&self.import_select).small()),
                    )
                    .when(import_kind == ImportKind::OpenApi, |this| {
                        this.child(
                            h_flex()
                                .gap_2()
                                .child(Input::new(&self.openapi_spec_input))
                                .child(
                                    Button::new("browse-spec")
                                        .outline()
                                        .icon(IconName::FolderOpen)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.handle_browse_spec_file(window, cx)
                                        })),
                                ),
                        )
                        .child(
                            Switch::new("openapi-inherit-all")
                                .small()
                                .label("All requests inherit the collection's auth")
                                .checked(self.openapi_inherit_all)
                                .on_click(cx.listener(|this, checked, _window, cx| {
                                    this.openapi_inherit_all = *checked;
                                    cx.notify();
                                })),
                        )
                    })
                    .when(import_kind == ImportKind::Wsdl, |this| {
                        this.child(h_flex().child(Input::new(&self.wsdl_spec_input)))
                    })
                    .when(import_kind == ImportKind::Bruno, |this| {
                        this.child(
                            h_flex()
                                .gap_2()
                                .child(Input::new(&self.bruno_folder_input))
                                .child(
                                    Button::new("browse-bruno")
                                        .outline()
                                        .icon(IconName::FolderOpen)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.handle_browse_bruno_folder(window, cx)
                                        })),
                                ),
                        )
                        .child(div().text_xs().text_color(label_color).child(
                            "Saving converts the collection into the path below. The Bruno files are not changed.",
                        ))
                    }),
            )
            .child(
                // Directory path input
                v_flex().gap_2().children([
                    div()
                        .text_sm()
                        .font_medium()
                        .text_color(cx.theme().muted_foreground)
                        .child("Collection Path"),
                    h_flex().gap_2().child(Input::new(&self.path_input)).child(
                        Button::new("browse_path")
                            .outline()
                            .icon(IconName::FolderOpen)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.handle_browse_directory(window, cx)
                            })),
                    ),
                ]),
            )
            .child(match self.existing_format(cx) {
                // An existing collection keeps its format, so show what it is.
                Some(format) => v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .font_medium()
                            .text_color(cx.theme().muted_foreground)
                            .child("Format"),
                    )
                    .child(div().text_sm().child(format.label()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(format.description()),
                    ),
                // Bruno collections are converted to the native format.
                None if import_kind == ImportKind::Bruno => v_flex(),
                // A new collection picks one (kept at the bottom of the form).
                None => v_flex().gap_2().child(
                    h_flex().gap_2().items_center().child(
                        Switch::new("use-opencollection")
                            .small()
                            .label("Use OpenCollection format")
                            .checked(self.use_opencollection)
                            .on_click(cx.listener(|this, checked, _window, cx| {
                                this.use_opencollection = *checked;
                                cx.notify();
                            })),
                    ),
                ),
            })
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        Switch::new("require-environment")
                            .small()
                            .label("Require an environment")
                            .checked(self.require_environment)
                            .on_click(cx.listener(|this, checked, _window, cx| {
                                this.require_environment = *checked;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(
                                "Requests can't use No environment. They open with the default environment, or the first one.",
                            ),
                    ),
            )
    }

    /// The Collection tab: a horizontal split with the form on the left and the
    /// docs view/editor on the right.
    fn render_collection_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        // A folder of .http files has nowhere to keep docs.
        if !self.keeps_collection_settings(cx) {
            return v_flex()
                .size_full()
                .max_w(px(560.))
                .overflow_y_scrollbar()
                .child(self.render_collection_form(cx))
                .into_any_element();
        }
        h_resizable("collection-docs")
            .with_state(&self.docs_split_state)
            .child(
                resizable_panel()
                    .size(px(420.))
                    .size_range(px(280.)..gpui::Pixels::MAX)
                    .child(
                        v_flex()
                            .size_full()
                            .overflow_y_scrollbar()
                            .child(self.render_collection_form(cx)),
                    ),
            )
            .child(resizable_panel().child(v_flex().size_full().child(self.render_docs_pane(cx))))
            .into_any_element()
    }

    /// Whether the collection's format stores docs, variables and auth. A
    /// folder of .http files does not, so those parts are hidden.
    fn keeps_collection_settings(&self, cx: &App) -> bool {
        self.existing_format(cx) != Some(super::CollectionFormat::Http)
    }

    /// The docs pane: a toggle between a rendered markdown preview and a
    /// markdown code editor.
    fn render_docs_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_editing = self.docs_editing;
        // The button shows the action it performs: while previewing it offers
        // Edit (pen); while editing it offers Preview (eye).
        let toggle_icon = if is_editing {
            IconName::Eye
        } else {
            IconName::SquarePen
        };

        let body = if is_editing {
            // The code editor must fill the remaining height. Wrap in a flex
            // container that can shrink (min_h_0) so the Input's h_full resolves.
            div()
                .flex_1()
                .min_h_0()
                .child(
                    Editor::new(&self.docs_input)
                        .h_full()
                        .p_0()
                        .border_0()
                        .rounded_none(),
                )
                .into_any_element()
        } else {
            let md = self.docs_input.read(cx).value().to_string();
            let empty = md.trim().is_empty();
            if empty {
                div()
                    .flex_1()
                    .min_h_0()
                    .p_3()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child("No docs yet. Click the edit button to write Markdown documentation for this collection.")
                    .into_any_element()
            } else {
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_3()
                    .child(text::markdown(md).selectable(true))
                    .into_any_element()
            }
        };

        // Floating edit/preview toggle in the top-right corner, overlaid on the
        // content instead of a dedicated header row.
        let toggle = div()
            .absolute()
            .top_2()
            .right_2()
            .rounded_md()
            .bg(cx.theme().background)
            .child(
                Button::new("toggle-docs-edit")
                    .small()
                    .ghost()
                    .icon(Icon::new(toggle_icon).size(px(14.)))
                    .on_click(cx.listener(|this, _, _window, cx| {
                        this.docs_editing = !this.docs_editing;
                        cx.notify();
                    })),
            );

        v_flex()
            .flex_1()
            .min_h_0()
            .relative()
            .child(body)
            .child(toggle)
    }

    fn render_environments_tab(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().flex_1().child(self.environment_editor.clone())
    }

    fn render_tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // The segmented trough is full-bleed, so inset it with a wrapper.
        div().p(px(6.)).min_w_0().child(
            TabBar::new("collection-tabs")
                .segmented()
                .selected_index(self.active_tab)
                .on_click(cx.listener(|this, _ix: &usize, _window, cx| {
                    this.set_active_tab(*_ix, cx);
                }))
                .child(Tab::new().label("Collection"))
                .child(Tab::new().label("Environments"))
                .when(self.keeps_collection_settings(cx), |this| {
                    this.child(Tab::new().label("Vars"))
                        .child(Tab::new().label("Auth"))
                }),
        )
    }

    fn render_tab_content(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div().flex_1().size_full().child(match self.active_tab {
            0 => {
                let content = self.render_collection_tab(cx);
                div().size_full().child(content)
            }
            1 => {
                let content = self.render_environments_tab(cx);
                div().child(content)
            }
            2 => div().size_full().child(self.render_vars_tab(cx)),
            3 => div().size_full().child(self.auth_editor.clone()),
            _ => {
                let content = self.render_collection_tab(cx);
                div().child(content)
            }
        })
    }

    /// Vars tab: editable collection-level variables (top) + read-only runtime
    /// variable inspector (bottom) for this collection.
    fn render_vars_tab(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .child(div().flex_1().min_h_0().child(self.vars_editor.clone())),
            )
            .child(
                v_flex()
                    .h(px(220.))
                    .border_t_1()
                    .border_color(_cx.theme().border)
                    .child(self.vars_view.clone()),
            )
    }

    /// The environment settings as filled in.
    fn environment_settings(&self, cx: &App) -> EnvironmentSettings {
        EnvironmentSettings {
            default_environment: self
                .environment_editor
                .read(cx)
                .default_environment_name(cx),
            require_environment: self.require_environment,
        }
    }

    // Event handlers
    fn handle_save_collection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let collection_data = self.get_collection_data_for_save(cx);

        // Get current path from input
        let current_path = self.path_input.read(cx).value().to_string();

        // Save collection to file
        if current_path.is_empty() {
            window.push_notification(
                (
                    NotificationType::Error,
                    "Can't save collection, no path specified",
                ),
                cx,
            );
            return;
        }

        if self.selected_import(cx) == ImportKind::Bruno {
            self.import_from_bruno(collection_data, current_path, window, cx);
            return;
        }

        // An existing collection keeps its format.
        let existing_format = CollectionManager::global(cx)
            .read(cx)
            .get_collection_by_path(&current_path)
            .map(|info| info.format);
        let format = match existing_format {
            Some(super::CollectionFormat::Http) => super::CollectionFormat::Http,
            _ if self.use_opencollection => super::CollectionFormat::OpenCollection,
            _ => super::CollectionFormat::Broquest,
        };

        let environment_settings = self.environment_settings(cx);

        // Save to database first to get proper ID
        remember_collection(
            collection_data.collection.name.clone(),
            current_path.clone(),
            format,
            environment_settings.clone(),
            cx,
        );

        let use_opencollection = self.use_opencollection;
        let manager = CollectionManager::global(cx);
        let save_result = manager.update(cx, |collection_manager, cx| {
            // If the collection already exists in the manager, save in its
            // current format; otherwise create it in the chosen format.
            if collection_manager
                .get_collection_by_path(&current_path)
                .is_none()
                && use_opencollection
            {
                collection_manager.create_opencollection(&collection_data, &current_path, cx)?;
            } else {
                collection_manager.save_collection(&collection_data, &current_path, cx)?;
            }
            collection_manager.set_environment_settings(&current_path, environment_settings, cx);
            anyhow::Ok(())
        });

        match save_result {
            Ok(()) => {
                // Update stored state so subsequent saves use fresh data
                self.collection_path = current_path.clone();
                self.collection_data = collection_data.clone();

                tracing::info!("Collection saved successfully to: {}", current_path);
                tracing::info!("Collection name: {}", collection_data.collection.name);

                // Import from the selected spec source, if any. The selection
                // is reset afterwards so subsequent saves don't re-run the
                // import (which would duplicate the imported environment).
                match self.selected_import(cx) {
                    ImportKind::OpenApi => {
                        if let Some(spec_path_value) = self.openapi_spec_path.clone() {
                            self.import_from_openapi(
                                &spec_path_value,
                                &current_path,
                                self.openapi_inherit_all,
                                window,
                                cx,
                            );
                        }
                        self.reset_import_selection(window, cx);
                    }
                    ImportKind::Wsdl => {
                        let wsdl_url = self.wsdl_spec_input.read(cx).value().to_string();
                        if !wsdl_url.is_empty() {
                            self.import_from_wsdl_url(&wsdl_url, &current_path, window, cx);
                        }
                        self.reset_import_selection(window, cx);
                    }
                    // Bruno has its own way of saving, above.
                    ImportKind::None | ImportKind::Bruno => {}
                }

                // Show success notification
                window.push_notification(
                    (NotificationType::Success, "Collection saved successfully."),
                    cx,
                );
            }
            Err(e) => {
                tracing::error!("Failed to save collection: {}", e);

                window
                    .push_notification((NotificationType::Error, "Failed to save collection."), cx);
            }
        }

        // Save secrets
        if let Err(e) = self.save_secrets(cx) {
            tracing::error!("Failed to save secrets: {}", e);
        } else {
            tracing::info!("Secrets saved successfully");
        }
    }

    /// Clear the import selection and spec inputs after an import has been
    /// triggered, so saving the collection again doesn't re-run the import.
    fn reset_import_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.openapi_spec_path = None;
        self.openapi_inherit_all = false;
        self.openapi_spec_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        self.wsdl_spec_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        self.bruno_folder_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        self.import_select.update(cx, |select, cx| {
            select.set_selected_index(Some(IndexPath::default().row(0)), window, cx);
        });
        cx.notify();
    }

    fn handle_browse_directory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select a directory for the collection".into()),
        });

        cx.spawn_in(window, async move |this, window| {
            let path = path.await.ok()?.ok()??;
            let dir = path.first()?.clone();
            this.update_in(window, |this, window, cx| {
                this.set_collection_dir(dir, window, cx);
            })
            .log_err()
            .ok()
        })
        .detach();
    }

    /// Fill in the folder picked for the collection.
    fn set_collection_dir(
        &mut self,
        mut dir: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // An import needs a folder of its own, so in one with files it gets a
        // new folder named after the collection.
        let name = sanitize_name(self.name_input.read(cx).value().trim());
        if self.selected_import(cx) == ImportKind::Bruno && !name.is_empty() && !is_empty_dir(&dir)
        {
            dir.push(name);
        }
        self.path_input.update(cx, |input, cx| {
            input.set_value(dir.to_string_lossy().to_string(), window, cx);
        });
    }

    fn handle_browse_bruno_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select Bruno collection".into()),
        });

        cx.spawn_in(window, async move |this, window| {
            let path = path.await.ok()?.ok()??;
            let source = path.first()?.clone();
            this.update_in(window, |this, window, cx| {
                this.set_bruno_folder(&source, window, cx);
            })
            .log_err()
            .ok()
        })
        .detach();
    }

    fn set_name(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        self.name_input.update(cx, |input, cx| {
            input.set_value(name, window, cx);
            // Only typing emits this, and the tab's title follows it.
            cx.emit(InputEvent::Change);
        });
    }

    /// Fill in the Bruno collection to import, and its name when the new
    /// collection has none.
    fn set_bruno_folder(&mut self, source: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let name = match bruno_collection_name(source) {
            Ok(name) => name,
            Err(e) => {
                notify_bruno_error(&e, window, cx);
                return;
            }
        };
        self.bruno_folder_input.update(cx, |input, cx| {
            input.set_value(source.to_string_lossy().to_string(), window, cx);
        });
        if self.name_input.read(cx).value().trim().is_empty() {
            self.set_name(name, window, cx);
        }
        cx.notify();
    }

    /// Set the form to import the Bruno collection in `source`.
    pub(crate) fn select_bruno_import(
        &mut self,
        source: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.import_select.update(cx, |select, cx| {
            select.set_selected_value(&ImportKind::Bruno, window, cx);
        });
        self.set_bruno_folder(source, window, cx);
    }

    /// Convert the picked Bruno collection into `path` and show the result in
    /// this editor.
    fn import_from_bruno(
        &mut self,
        form: CollectionToml,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let source = self.bruno_folder_input.read(cx).value().trim().to_string();
        if source.is_empty() {
            window.push_notification(
                (
                    NotificationType::Error,
                    "Select the folder of the Bruno collection to import.",
                ),
                cx,
            );
            return;
        }

        cx.spawn_in(window, async move |this, window| {
            let dir = PathBuf::from(&path);
            let result = window
                .background_executor()
                .spawn(async move { import_bruno_collection(Path::new(&source), &dir, form) })
                .await;
            this.update_in(window, |this, window, cx| {
                let loaded = result.and_then(|import| {
                    let toml = CollectionManager::global(cx).update(cx, |manager, cx| {
                        manager.load_collection_toml(Path::new(&path), cx)
                    })?;
                    Ok((import, toml))
                });
                match loaded {
                    Ok((import, toml)) => this.show_bruno_import(import, toml, path, window, cx),
                    Err(e) => notify_bruno_error(&e, window, cx),
                }
            })
            .log_err()
            .ok()
        })
        .detach();
    }

    /// Edit the collection an import has made, and list what it left out.
    fn show_bruno_import(
        &mut self,
        import: BrunoImport,
        toml: CollectionToml,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let collection = &toml.collection;
        let settings = self.environment_settings(cx);
        remember_collection(
            collection.name.clone(),
            path.clone(),
            super::CollectionFormat::Broquest,
            settings.clone(),
            cx,
        );
        CollectionManager::global(cx).update(cx, |manager, cx| {
            manager.set_environment_settings(&path, settings, cx);
        });
        // Secrets are not in the files, and loading the environments below
        // clears the ones that were filled in.
        self.environment_editor
            .read(cx)
            .save_secrets(&collection.name, cx)
            .log_err()
            .ok();

        self.set_name(collection.name.clone(), window, cx);
        self.docs_input.update(cx, |input, cx| {
            input.set_value(collection.docs.clone().unwrap_or_default(), window, cx);
        });
        self.auth_editor.update(cx, |editor, cx| {
            let auth = collection.auth.clone().unwrap_or(AuthType::None);
            editor.set_auth(&auth, window, cx);
        });
        self.vars_editor.update(cx, |editor, cx| {
            editor.set_pairs(&collection.vars, window, cx);
        });
        self.vars_view.update(cx, |view, cx| {
            view.set_collection(Some(path.clone()), cx);
        });
        self.reload_environments(&path, window, cx);
        self.collection_path = path;
        self.collection_data = toml;
        self.reset_import_selection(window, cx);

        window.push_notification(
            (
                NotificationType::Success,
                SharedString::from(match import.requests {
                    1 => "Imported 1 request from Bruno.".to_string(),
                    n => format!("Imported {n} requests from Bruno."),
                }),
            ),
            cx,
        );
        if !import.warnings.is_empty() {
            show_import_warnings(import.warnings, window, cx);
        }
    }

    fn handle_browse_spec_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let spec_input = self.openapi_spec_input.clone();
        let path = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select OpenAPI spec file".into()),
        });

        cx.spawn_in(window, async move |entity, window| {
            if let Some(path) = path.await.ok()?.ok()?
                && let Some(file_path) = path.first()
                && let Some(file_str) = file_path.to_str()
            {
                let file_str = file_str.to_string();
                window
                    .update(|window, cx| {
                        spec_input.update(cx, |input, cx| {
                            input.set_value(file_str.clone(), window, cx);
                        });
                        // Update the parent struct's stored path via entity update
                        let _ = entity
                            .update(cx, |this: &mut Self, cx| {
                                this.openapi_spec_path = Some(file_str);
                                cx.notify();
                            })
                            .log_err();
                    })
                    .ok();
            }
            Some(())
        })
        .detach();
    }

    fn import_from_wsdl_url(
        &mut self,
        wsdl_url: &str,
        collection_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let wsdl_url = wsdl_url.to_string();
        let collection_path = collection_path.to_string();
        let manager = CollectionManager::global(cx);

        cx.spawn_in(window, async move |entity, window| {
            match super::wsdl::import_from_wsdl_url(&wsdl_url).await {
                Ok(result) => {
                    match manager.update(window, |collection_manager, cx| {
                        if let Err(e) = collection_manager.add_environment_to_collection(
                            &collection_path,
                            result.environment,
                            cx,
                        ) {
                            tracing::error!("Failed to add environment to collection: {}", e);
                        }

                        for (group_name, requests) in result.groups {
                            if let Err(e) =
                                collection_manager.create_group(&collection_path, &group_name, cx)
                            {
                                tracing::error!("Failed to create group '{}': {}", group_name, e);
                            }

                            for request in requests {
                                let request_name = request.name.clone();
                                if let Err(e) = collection_manager.save_request(
                                    &collection_path,
                                    &request,
                                    &request_name,
                                    Some(&group_name),
                                    cx,
                                ) {
                                    tracing::error!(
                                        "Failed to save request '{}': {}",
                                        request_name,
                                        e
                                    );
                                }
                            }
                        }

                        for request in result.requests {
                            let request_name = request.name.clone();
                            if let Err(e) = collection_manager.save_request(
                                &collection_path,
                                &request,
                                &request_name,
                                None,
                                cx,
                            ) {
                                tracing::error!("Failed to save request '{}': {}", request_name, e);
                            }
                        }
                        Ok::<(), anyhow::Error>(())
                    }) {
                        Ok(()) => {
                            window
                                .update(|window, cx| {
                                    window.push_notification(
                                        (NotificationType::Success, "WSDL imported successfully."),
                                        cx,
                                    );
                                    let _ = entity
                                        .update(cx, |this, cx| {
                                            this.reload_environments(&collection_path, window, cx);
                                        })
                                        .log_err();
                                })
                                .ok();
                        }
                        _ => {
                            tracing::error!("Failed to update global state during WSDL import");
                        }
                    }
                }
                Err(e) => {
                    tracing::error!("Failed to import WSDL: {}", e);
                    window
                        .update(|window, cx| {
                            window.push_notification(
                                (NotificationType::Error, "Failed to import WSDL."),
                                cx,
                            );
                        })
                        .ok();
                }
            }

            Some(())
        })
        .detach();
    }

    fn import_from_openapi(
        &mut self,
        spec_path: &str,
        collection_path: &str,
        inherit_all: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let spec_path = spec_path.to_string();
        let collection_path = collection_path.to_string();
        let manager = CollectionManager::global(cx);

        cx.spawn_in(window, async move |entity, window| {
            match OpenAPIImporter::from_path(&spec_path) {
                Ok(importer) => {
                    let importer = importer.inherit_all(inherit_all);
                    match importer.import() {
                        Ok(result) => {
                            // Import is successful, now update the collection manager
                            match manager.update(window, |collection_manager, cx| {
                                // First, create the Default environment with baseUrl variable
                                // We need to update the collection to include this environment
                                if let Err(e) = collection_manager.add_environment_to_collection(
                                    &collection_path,
                                    result.environment,
                                    cx,
                                ) {
                                    tracing::error!(
                                        "Failed to add environment to collection: {}",
                                        e
                                    );
                                }

                                // Secured requests inherit this, so set it
                                // unless the collection already has auth.
                                let applied_auth = result.auth.filter(|auth| {
                                    collection_manager
                                        .set_collection_auth_if_unset(
                                            &collection_path,
                                            auth.clone(),
                                            cx,
                                        )
                                        .inspect_err(|e| {
                                            tracing::error!("Failed to set collection auth: {}", e)
                                        })
                                        .unwrap_or(false)
                                });

                                // Create groups and requests
                                for (group_name, requests) in result.groups {
                                    if let Err(e) = collection_manager.create_group(
                                        &collection_path,
                                        &group_name,
                                        cx,
                                    ) {
                                        tracing::error!(
                                            "Failed to create group '{}': {}",
                                            group_name,
                                            e
                                        );
                                    }

                                    for request in requests {
                                        let request_name = request.name.clone();
                                        if let Err(e) = collection_manager.save_request(
                                            &collection_path,
                                            &request,
                                            &request_name,
                                            Some(&group_name),
                                            cx,
                                        ) {
                                            tracing::error!(
                                                "Failed to save request '{}': {}",
                                                request_name,
                                                e
                                            );
                                        }
                                    }
                                }

                                // Add root-level requests
                                for request in result.requests {
                                    let request_name = request.name.clone();
                                    if let Err(e) = collection_manager.save_request(
                                        &collection_path,
                                        &request,
                                        &request_name,
                                        None,
                                        cx,
                                    ) {
                                        tracing::error!(
                                            "Failed to save request '{}': {}",
                                            request_name,
                                            e
                                        );
                                    }
                                }
                                Ok::<_, anyhow::Error>(applied_auth)
                            }) {
                                Ok(applied_auth) => {
                                    window
                                        .update(|window, cx| {
                                            window.push_notification(
                                                (
                                                    NotificationType::Success,
                                                    "OpenAPI spec imported successfully.",
                                                ),
                                                cx,
                                            );
                                            let _ = entity
                                                .update(cx, |this, cx| {
                                                    this.reload_environments(
                                                        &collection_path,
                                                        window,
                                                        cx,
                                                    );
                                                    // Saving the editor writes its
                                                    // auth, so keep it in step.
                                                    if let Some(auth) = &applied_auth {
                                                        this.collection_data.collection.auth =
                                                            Some(auth.clone());
                                                        this.auth_editor.update(
                                                            cx,
                                                            |editor, cx| {
                                                                editor.set_auth(auth, window, cx);
                                                            },
                                                        );
                                                    }
                                                })
                                                .log_err();
                                        })
                                        .ok();
                                }
                                _ => {
                                    tracing::error!("Failed to update global state during import");
                                }
                            }
                        }
                        Err(e) => {
                            tracing::error!("Failed to import OpenAPI spec: {}", e);
                            window
                                .update(|window, cx| {
                                    window.push_notification(
                                        (NotificationType::Error, "Failed to import OpenAPI spec."),
                                        cx,
                                    );
                                })
                                .ok();
                        }
                    }
                }
                Err(e) => {
                    tracing::error!("Failed to parse OpenAPI spec: {}", e);
                    window
                        .update(|window, cx| {
                            window.push_notification(
                                (
                                    NotificationType::Error,
                                    "Failed to parse OpenAPI spec file.",
                                ),
                                cx,
                            );
                        })
                        .ok();
                }
            }

            Some(())
        })
        .detach();
    }

    /// Get the name input entity for external subscriptions
    pub fn name_input(&self) -> &Entity<InputState> {
        &self.name_input
    }
}

impl Focusable for CollectionEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for CollectionEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .track_focus(&self.focus_handle)
            .key_context(CONTEXT)
            .on_action(
                cx.listener(|this: &mut CollectionEditor, &Save, window, cx| {
                    this.handle_save_collection(window, cx);
                }),
            )
            .on_action(
                cx.listener(|this: &mut CollectionEditor, &ToggleDocsEdit, window, cx| {
                    this.on_toggle_docs_edit(&ToggleDocsEdit, window, cx);
                }),
            )
            .flex_1()
            .size_full()
            .child(
                // Tab bar
                self.render_tab_bar(cx),
            )
            .child(
                // Tab content
                self.render_tab_content(cx),
            )
            .child(
                // Save button at the bottom
                h_flex()
                    .gap_2()
                    .p_3()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .justify_end()
                    .child(
                        Button::new("save_collection_bottom")
                            .primary()
                            .compact()
                            .icon(IconName::Save)
                            .label("Save Collection")
                            // The shortcut as bound, which the user can change.
                            .children(Kbd::binding_for_action(&Save, Some(CONTEXT), window))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.handle_save_collection(window, cx)
                            })),
                    ),
            )
    }
}

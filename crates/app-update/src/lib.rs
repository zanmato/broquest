//! Self-updating from GitHub releases for gpui-component apps.
//!
//! At start the app checks for a newer release and, unless the user skipped
//! that version, asks in a dialog whether to update, with the release notes
//! rendered from Markdown. Update and Restart downloads the release, checks it
//! against the release's signed `SHA256SUMS`, installs it and relaunches:
//!
//! - a portable install (the executable's directory is writable) has its
//!   executable swapped for the release's,
//! - an install a Debian package owns gets the release's `.deb` through
//!   `pkexec apt-get install`, which asks for the user's password,
//! - an install in the Nix store is left to Nix: no checks, no prompt,
//! - anything else is sent to the release page.
//!
//! Later checks, once an hour, only show a button in the title bar
//! ([`update_button`]), so the dialog never opens in the middle of work.
//!
//! An app calls [`init`] once with its [`UpdateConfig`], [`attach`] from its
//! root view, and renders [`update_button`] in its title bar. Nothing here is
//! specific to one app, so the crate can be copied as is.
//!
//! To try the flow against the latest release, start the app with the
//! variable named in [`UpdateConfig::force_env`] set, such as
//! `BROQUEST_FORCE_UPDATE=1`: the latest release then counts as newer, a
//! skipped version is offered again, and Update and Restart reinstalls it.

mod install;
mod release;
mod ui;
mod verify;

pub use install::InstallMethod;
pub use release::ReleaseInfo;
pub use ui::{UpdateStrings, attach, check_for_updates, open_release_notes, update_button};

use gpui::{App, AppContext as _, Context, Entity, EventEmitter, Global, SharedString, Task};
use std::sync::Arc;
use std::time::Duration;

/// The release asset with this platform's executable, and the path of the
/// executable inside it (the asset's own name for a bare executable).
#[derive(Clone, Copy, Debug)]
pub struct PortableAsset {
    pub name: &'static str,
    pub executable: &'static str,
}

/// What the updater needs to know of the app.
#[derive(Clone)]
pub struct UpdateConfig {
    /// Shown in the dialog, as in "Broquest".
    pub app_name: SharedString,
    /// The directory under the platform's local data directory the app keeps
    /// its files in, as in "broquest".
    pub data_dir_name: &'static str,
    /// The executable's name without `.exe`.
    pub executable_name: &'static str,
    pub github_owner: &'static str,
    pub github_repo: &'static str,
    /// Usually `env!("CARGO_PKG_VERSION")`.
    pub current_version: &'static str,
    /// The minisign public key `SHA256SUMS` is signed with. Without one only
    /// the checksums and TLS vouch for a download.
    pub public_key: Option<&'static str>,
    /// `None` on platforms no executable is released for.
    pub portable_asset: Option<PortableAsset>,
    /// The Debian package name when the release carries
    /// `{package}_{version}_{arch}.deb`.
    pub deb_package: Option<&'static str>,
    /// An environment variable that, set to anything but `0`, makes the
    /// latest release count as newer, for trying the update flow.
    pub force_env: &'static str,
    pub check_interval: Duration,
    /// Whether the periodic checks run, read before each one.
    pub enabled: fn(&App) -> bool,
    pub strings: UpdateStrings,
}

impl UpdateConfig {
    fn forced(&self) -> bool {
        std::env::var_os(self.force_env).is_some_and(|value| !value.is_empty() && value != "0")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateState {
    /// Up to date, or not checked yet.
    Idle,
    Available(ReleaseInfo),
    /// Downloading or installing; the app restarts when it is done.
    Updating(ReleaseInfo),
}

/// Something for one view to show. With several windows each has a view
/// attached, so what is shown is taken from the updater once, by the active
/// window first ([`Updater::take_prompt`], [`Updater::take_answer`]).
#[derive(Clone, Debug)]
pub enum UpdateEvent {
    /// A release to offer in the dialog.
    Prompt,
    /// The answer to a check the user asked for.
    Answer,
}

/// What a check the user asked for found, when it is no release to offer.
#[derive(Clone, Debug)]
pub enum CheckAnswer {
    /// Nothing newer.
    UpToDate,
    /// The install is a package manager's to update.
    Managed,
    /// The check failed.
    Failed(SharedString),
}

pub struct Updater {
    config: Arc<UpdateConfig>,
    state: UpdateState,
    method: InstallMethod,
    updated_from: Option<String>,
    skipped: Option<String>,
    prompt: Option<ReleaseInfo>,
    answer: Option<CheckAnswer>,
}

impl EventEmitter<UpdateEvent> for Updater {}

struct GlobalUpdater(Entity<Updater>);

impl Global for GlobalUpdater {}

/// Installs the updater and starts checking. Call once, before the first
/// window opens.
pub fn init(config: UpdateConfig, cx: &mut App) -> Entity<Updater> {
    let updater = cx.new(|cx| {
        let mut updater = Updater {
            updated_from: install::take_updated_from(&config),
            skipped: install::read_skipped_version(&config),
            config: Arc::new(config),
            state: UpdateState::Idle,
            method: InstallMethod::Manual,
            prompt: None,
            answer: None,
        };
        updater.start_polling(cx);
        updater
    });
    cx.set_global(GlobalUpdater(updater.clone()));
    updater
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CheckKind {
    /// The first check of a run, which may open the dialog.
    Startup,
    /// A later periodic check, which only updates the title bar button.
    Periodic,
    /// Asked for from a menu: always answers.
    Manual,
}

impl Updater {
    /// `None` when [`init`] has not run, as in tests that build the app
    /// without running `main`.
    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalUpdater>()
            .map(|global| global.0.clone())
    }

    pub fn config(&self) -> &UpdateConfig {
        &self.config
    }

    pub fn state(&self) -> &UpdateState {
        &self.state
    }

    pub fn install_method(&self) -> &InstallMethod {
        &self.method
    }

    /// Replaces the texts, for an app that changes language while running.
    /// A dialog already open keeps the texts it opened with.
    pub fn set_strings(&mut self, strings: UpdateStrings, cx: &mut Context<Self>) {
        Arc::make_mut(&mut self.config).strings = strings;
        cx.notify();
    }

    /// The release to show in the title bar: one is available and the user
    /// has not skipped it.
    pub fn offered(&self) -> Option<&ReleaseInfo> {
        match &self.state {
            UpdateState::Available(release) if !self.is_skipped(release) => Some(release),
            _ => None,
        }
    }

    fn is_skipped(&self, release: &ReleaseInfo) -> bool {
        !self.config.forced() && self.skipped.as_deref() == Some(release.version.as_str())
    }

    /// The release a view should open the dialog for, once.
    pub fn take_prompt(&mut self) -> Option<ReleaseInfo> {
        self.prompt.take()
    }

    /// The answer to a check the user asked for, once.
    pub fn take_answer(&mut self) -> Option<CheckAnswer> {
        self.answer.take()
    }

    fn answer(&mut self, answer: CheckAnswer, cx: &mut Context<Self>) {
        self.answer = Some(answer);
        cx.emit(UpdateEvent::Answer);
    }

    /// The version that ran before the update applied on the previous run,
    /// once.
    pub fn take_updated_from(&mut self) -> Option<String> {
        self.updated_from.take()
    }

    /// Stops offering `version`, at start and in the title bar, until a newer
    /// one is out.
    pub fn skip(&mut self, version: &str, cx: &mut Context<Self>) {
        if let Err(error) = install::write_skipped_version(&self.config, version) {
            tracing::warn!("Failed to remember the skipped version: {error:#}");
        }
        self.skipped = Some(version.to_string());
        cx.notify();
    }

    fn start_polling(&mut self, cx: &mut Context<Self>) {
        let interval = self.config.check_interval;
        cx.spawn(async move |this, cx| {
            let mut kind = CheckKind::Startup;
            loop {
                let Ok(check) = this.update(cx, |this, cx| {
                    ((this.config.enabled)(cx) || this.config.forced())
                        .then(|| this.check(kind, cx))
                }) else {
                    return;
                };
                if let Some(check) = check {
                    check.await;
                }
                kind = CheckKind::Periodic;
                cx.background_executor().timer(interval).await;
            }
        })
        .detach();
    }

    /// Checks now and answers with a dialog, or a notification when nothing is
    /// newer, whatever the setting for periodic checks says.
    pub fn check_now(&mut self, cx: &mut Context<Self>) -> Task<()> {
        self.check(CheckKind::Manual, cx)
    }

    fn check(&mut self, kind: CheckKind, cx: &mut Context<Self>) -> Task<()> {
        let config = self.config.clone();
        cx.spawn(async move |this, cx| {
            let result = smol::unblock(move || {
                let method = install::detect(&config);
                // A package manager that owns the install updates it, so
                // GitHub is not asked at all.
                if method == InstallMethod::Managed {
                    return Ok((method, None));
                }
                release::latest_newer(&config, config.forced()).map(|found| (method, found))
            })
            .await;
            this.update(cx, |this, cx| this.checked(kind, result, cx))
                .ok();
        })
    }

    fn checked(
        &mut self,
        kind: CheckKind,
        result: anyhow::Result<(InstallMethod, Option<ReleaseInfo>)>,
        cx: &mut Context<Self>,
    ) {
        let found = match result {
            Ok((method, found)) => {
                self.method = method;
                found
            }
            Err(error) => {
                tracing::error!("Failed to check for updates: {error:#}");
                if kind == CheckKind::Manual {
                    self.answer(CheckAnswer::Failed(format!("{error:#}").into()), cx);
                }
                return;
            }
        };
        // A running update reports its own result.
        if matches!(self.state, UpdateState::Updating(_)) {
            return;
        }
        match found {
            None => {
                self.state = UpdateState::Idle;
                if kind == CheckKind::Manual && self.method == InstallMethod::Managed {
                    self.answer(CheckAnswer::Managed, cx);
                } else if kind == CheckKind::Manual {
                    self.answer(CheckAnswer::UpToDate, cx);
                }
            }
            Some(release) => {
                let prompt = match kind {
                    CheckKind::Manual => true,
                    CheckKind::Startup => !self.is_skipped(&release),
                    CheckKind::Periodic => false,
                };
                if prompt {
                    self.prompt = Some(release.clone());
                }
                self.state = UpdateState::Available(release);
                if prompt {
                    cx.emit(UpdateEvent::Prompt);
                }
            }
        }
        cx.notify();
    }

    /// Downloads, verifies and installs the available release, then restarts
    /// the app. An install that cannot update itself opens the release page.
    /// On failure the release is offered again and the error returned.
    pub fn update_and_restart(&mut self, cx: &mut Context<Self>) -> Task<anyhow::Result<()>> {
        let UpdateState::Available(release) = self.state.clone() else {
            return Task::ready(Ok(()));
        };
        let method = self.method.clone();
        if method == InstallMethod::Manual {
            cx.open_url(&release.url);
            return Task::ready(Ok(()));
        }
        self.state = UpdateState::Updating(release.clone());
        cx.notify();

        let config = self.config.clone();
        cx.spawn(async move |this, cx| {
            let installing = release.clone();
            let result =
                smol::unblock(move || install::install(&config, &method, &installing)).await;
            match result {
                Ok(executable) => {
                    tracing::info!("Update applied, restarting...");
                    cx.update(|cx| {
                        // macOS relaunches the enclosing .app bundle, which
                        // GPUI finds itself.
                        if !cfg!(target_os = "macos") {
                            cx.set_restart_path(executable);
                        }
                        cx.restart();
                    });
                    Ok(())
                }
                Err(error) => {
                    tracing::error!("Failed to update: {error:#}");
                    this.update(cx, |this, cx| {
                        this.state = UpdateState::Available(release);
                        cx.notify();
                    })
                    .ok();
                    Err(error)
                }
            }
        })
    }
}

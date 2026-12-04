//! Reading releases from GitHub.

use crate::UpdateConfig;
use gpui::SharedString;
use semver::Version;

/// A release this install can update to, with what the dialog shows of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// Without the tag's `v`, as in `0.1.16`.
    pub version: String,
    /// The release body, Markdown, as written on GitHub.
    pub notes: Option<SharedString>,
    /// The release page.
    pub url: String,
    pub(crate) assets: Vec<Asset>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Asset {
    pub name: String,
    pub download_url: String,
}

impl ReleaseInfo {
    pub(crate) fn asset(&self, name: &str) -> anyhow::Result<&Asset> {
        self.assets
            .iter()
            .find(|asset| asset.name == name)
            .ok_or_else(|| anyhow::anyhow!("Release {} has no {name} asset", self.version))
    }
}

pub(crate) fn release_url(config: &UpdateConfig, version: &str) -> String {
    format!(
        "https://github.com/{}/{}/releases/tag/v{version}",
        config.github_owner, config.github_repo
    )
}

fn backend(config: &UpdateConfig) -> anyhow::Result<Box<dyn self_update::update::ReleaseUpdate>> {
    Ok(self_update::backends::github::Update::configure()
        .repo_owner(config.github_owner)
        .repo_name(config.github_repo)
        .bin_name(config.executable_name)
        .current_version(config.current_version)
        .show_output(false)
        .build()?)
}

fn info(config: &UpdateConfig, release: self_update::update::Release) -> ReleaseInfo {
    let version = release
        .version
        .strip_prefix('v')
        .unwrap_or(&release.version)
        .to_string();
    ReleaseInfo {
        url: release_url(config, &version),
        // GitHub keeps what the release form posted, Windows line endings included.
        notes: release
            .body
            .map(|body| body.replace("\r\n", "\n").trim().to_string())
            .filter(|body| !body.is_empty())
            .map(SharedString::from),
        assets: release
            .assets
            .into_iter()
            .map(|asset| Asset {
                name: asset.name,
                download_url: asset.download_url,
            })
            .collect(),
        version,
    }
}

/// The latest release when it is newer than this build, or whatever it is
/// when `force` is set (see [`UpdateConfig::force_env`]).
pub(crate) fn latest_newer(
    config: &UpdateConfig,
    force: bool,
) -> anyhow::Result<Option<ReleaseInfo>> {
    let release = info(config, backend(config)?.get_latest_release()?);
    let newer = Version::parse(&release.version)? > Version::parse(config.current_version)?;
    Ok((newer || force).then_some(release))
}

/// The release tagged `v{version}`, for showing its notes.
pub(crate) fn by_version(config: &UpdateConfig, version: &str) -> anyhow::Result<ReleaseInfo> {
    Ok(info(
        config,
        backend(config)?.get_release_version(&format!("v{version}"))?,
    ))
}

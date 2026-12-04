//! Downloading, verifying and installing a release: either swapping the
//! running executable for the release's own, or, for an install a Debian
//! package owns, installing the release's `.deb` through `pkexec apt-get`.

use crate::UpdateConfig;
use crate::release::ReleaseInfo;
use crate::verify::{
    CHECKSUMS_ASSET, CHECKSUMS_SIGNATURE_ASSET, sha256_of_file, verify_minisign, verify_sha256,
};
use anyhow::Context as _;
use std::path::{Path, PathBuf};

const UPDATED_FROM_MARKER: &str = ".updated_from";
const SKIPPED_VERSION_FILE: &str = "update-skipped-version";

/// How this install takes a new release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallMethod {
    /// The executable's directory is writable: the release's executable
    /// replaces it in place.
    Replace,
    /// A Debian package owns the executable: the release's `.deb` installs
    /// through `pkexec apt-get`, which asks for the user's password.
    Deb,
    /// A package manager that cannot take our packages owns the install (a
    /// Nix store path): it updates the app, so the updater stays quiet.
    Managed,
    /// None of the above: the user is sent to the release page.
    Manual,
}

/// What [`install`] needs to know of the running app.
pub(crate) fn detect(config: &UpdateConfig) -> InstallMethod {
    let Ok(executable) = std::env::current_exe() else {
        return InstallMethod::Manual;
    };
    if is_nix_store_path(&executable) {
        InstallMethod::Managed
    } else if config.portable_asset.is_some() && directory_is_writable(&executable) {
        InstallMethod::Replace
    } else if config.deb_package.is_some() && deb_owns(&executable) {
        InstallMethod::Deb
    } else {
        InstallMethod::Manual
    }
}

/// Nix keeps every package in a read-only store, `/nix/store` unless the
/// system moved it, and NixOS, nix-darwin and Home Manager all run it from
/// there. `NIX_STORE` names a moved store.
fn is_nix_store_path(executable: &Path) -> bool {
    let store = std::env::var_os("NIX_STORE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/nix/store"));
    executable.starts_with(store) || executable.starts_with("/nix/store")
}

/// Whether the running executable can be swapped in place, which takes
/// creating a file next to it. False for a `.deb` install in `/usr/bin`.
fn directory_is_writable(executable: &Path) -> bool {
    let Some(directory) = executable.parent() else {
        return false;
    };
    let probe = directory.join(format!(".app-update-probe-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            if let Err(error) = std::fs::remove_file(&probe) {
                tracing::warn!("Failed to remove update probe file: {error}");
            }
            true
        }
        Err(_) => false,
    }
}

const PKEXEC: &str = "/usr/bin/pkexec";
const APT_GET: &str = "/usr/bin/apt-get";

/// Whether dpkg lists `executable` as a file of an installed package, and the
/// tools to install another one as root are here.
fn deb_owns(executable: &Path) -> bool {
    if !cfg!(target_os = "linux") || !Path::new(PKEXEC).exists() || !Path::new(APT_GET).exists() {
        return false;
    }
    std::process::Command::new("dpkg-query")
        .arg("-S")
        .arg(executable)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Debian's name for this machine's architecture, as in the `.deb` file name.
fn deb_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

pub(crate) fn data_dir(config: &UpdateConfig) -> anyhow::Result<PathBuf> {
    Ok(dirs::data_local_dir()
        .context("Failed to get data directory")?
        .join(config.data_dir_name))
}

fn updates_dir(config: &UpdateConfig) -> anyhow::Result<PathBuf> {
    Ok(data_dir(config)?.join("updates"))
}

/// The version this install ran before the update applied on the previous
/// run, present only on the first launch after updating. Reading it removes it.
pub(crate) fn take_updated_from(config: &UpdateConfig) -> Option<String> {
    let marker = updates_dir(config).ok()?.join(UPDATED_FROM_MARKER);
    match std::fs::read_to_string(&marker) {
        Ok(version) => {
            if let Err(error) = std::fs::remove_file(&marker) {
                tracing::warn!("Failed to remove update marker file: {error}");
            }
            Some(version.trim().to_string())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            tracing::warn!("Failed to read update marker file: {error}");
            None
        }
    }
}

pub(crate) fn read_skipped_version(config: &UpdateConfig) -> Option<String> {
    let path = data_dir(config).ok()?.join(SKIPPED_VERSION_FILE);
    std::fs::read_to_string(path)
        .ok()
        .map(|version| version.trim().to_string())
        .filter(|version| !version.is_empty())
}

pub(crate) fn write_skipped_version(config: &UpdateConfig, version: &str) -> anyhow::Result<()> {
    let directory = data_dir(config)?;
    std::fs::create_dir_all(&directory)?;
    std::fs::write(directory.join(SKIPPED_VERSION_FILE), version)?;
    Ok(())
}

/// Downloads `release`, verifies it and installs it. Returns the path to
/// relaunch, resolved before the install, since on Linux the path of a
/// replaced executable reads back with a " (deleted)" suffix.
pub(crate) fn install(
    config: &UpdateConfig,
    method: &InstallMethod,
    release: &ReleaseInfo,
) -> anyhow::Result<PathBuf> {
    let executable = std::env::current_exe().context("Failed to resolve the executable path")?;
    let staged = stage(config, method, release)?;

    // Pinned when staged: a file swapped into the user-writable staging
    // directory since then is caught here.
    let expected_digest = std::fs::read_to_string(digest_path(&staged))
        .context("Downloaded update has no recorded digest")?;
    if sha256_of_file(&staged)? != expected_digest.trim() {
        if let Some(directory) = staged.parent() {
            std::fs::remove_dir_all(directory).ok();
        }
        anyhow::bail!("The downloaded update changed on disk and was discarded");
    }

    match method {
        InstallMethod::Replace => {
            self_update::self_replace::self_replace(&staged)
                .with_context(|| format!("Failed to replace {}", executable.display()))?;
        }
        InstallMethod::Deb => install_deb(&staged)?,
        InstallMethod::Managed | InstallMethod::Manual => {
            anyhow::bail!("This install cannot update itself")
        }
    }

    let updates = updates_dir(config)?;
    if let Err(error) = std::fs::write(updates.join(UPDATED_FROM_MARKER), config.current_version) {
        tracing::warn!("Failed to write update marker file: {error}");
    }
    if let Some(directory) = staged.parent()
        && let Err(error) = std::fs::remove_dir_all(directory)
    {
        tracing::warn!("Failed to remove staged update: {error}");
    }
    tracing::info!("Update {} installed", release.version);
    Ok(executable)
}

fn install_deb(package: &Path) -> anyhow::Result<()> {
    tracing::info!("Installing {} through pkexec", package.display());
    let output = std::process::Command::new(PKEXEC)
        .arg(APT_GET)
        // Waits for another package tool (a software centre, unattended
        // upgrades) to let go of the dpkg lock instead of failing at once.
        .args(["-o", "DPkg::Lock::Timeout=60", "install", "-y"])
        .arg(package)
        .output()
        .context("Failed to run pkexec")?;
    match output.status.code() {
        Some(0) => Ok(()),
        // pkexec's own codes: the prompt was dismissed, or polkit said no.
        Some(126) => anyhow::bail!("The password prompt was dismissed"),
        Some(127) => anyhow::bail!("Not authorized to install the package"),
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr
                .lines()
                .rev()
                .find(|line| line.starts_with("E:"))
                .or_else(|| stderr.lines().rev().find(|line| !line.trim().is_empty()))
                .unwrap_or("no output");
            anyhow::bail!("apt-get failed: {detail}")
        }
    }
}

fn digest_path(staged: &Path) -> PathBuf {
    let mut name = staged.file_name().unwrap_or_default().to_os_string();
    name.push(".sha256");
    staged.with_file_name(name)
}

/// Downloads and verifies what `method` installs, and keeps it under the
/// updates directory, per version, with its digest beside it. One staged on an
/// earlier try is used again.
fn stage(
    config: &UpdateConfig,
    method: &InstallMethod,
    release: &ReleaseInfo,
) -> anyhow::Result<PathBuf> {
    let (asset_name, executable_in_asset) = match method {
        InstallMethod::Replace => {
            let asset = config
                .portable_asset
                .context("No release is built for this platform")?;
            (asset.name.to_string(), Some(asset.executable))
        }
        InstallMethod::Deb => {
            let package = config.deb_package.context("No .deb is released")?;
            (
                format!("{package}_{}_{}.deb", release.version, deb_arch()),
                None,
            )
        }
        InstallMethod::Managed | InstallMethod::Manual => {
            anyhow::bail!("This install cannot update itself")
        }
    };

    let updates = updates_dir(config)?;
    let staged = match executable_in_asset {
        Some(_) => updates.join(&release.version).join(format!(
            "{}{}",
            config.executable_name,
            std::env::consts::EXE_SUFFIX
        )),
        None => updates.join(&release.version).join(&asset_name),
    };
    if staged.exists() && digest_path(&staged).exists() {
        return Ok(staged);
    }

    tracing::info!("Downloading update {} ({asset_name})", release.version);
    let asset = release.asset(&asset_name)?;
    let checksums = release.asset(CHECKSUMS_ASSET)?;

    // Starting from an empty directory drops releases staged earlier and
    // never applied. The download goes to a scratch directory and is renamed
    // into place, so an interrupted one never leaves a truncated file at the
    // staged path. The marker of the last update is kept.
    if updates.exists() {
        for entry in std::fs::read_dir(&updates)? {
            let entry = entry?;
            if entry.file_name() != UPDATED_FROM_MARKER {
                let path = entry.path();
                if path.is_dir() {
                    std::fs::remove_dir_all(&path)?;
                } else {
                    std::fs::remove_file(&path)?;
                }
            }
        }
    }
    let download_dir = updates.join("download");
    std::fs::create_dir_all(&download_dir)?;

    let archive_path = download_dir.join(&asset.name);
    download_asset(&asset.download_url, &archive_path)?;
    let checksums_path = download_dir.join(CHECKSUMS_ASSET);
    download_asset(&checksums.download_url, &checksums_path)?;

    // Verified before anything is extracted, installed or run. The checksum
    // file proves the bytes are the ones the release workflow produced, the
    // signature over that file proves the workflow was ours.
    let verification = (|| -> anyhow::Result<()> {
        let checksums_text = std::fs::read_to_string(&checksums_path)?;
        if let Some(public_key) = config.public_key {
            let signature_asset = release.asset(CHECKSUMS_SIGNATURE_ASSET)?;
            let signature_path = download_dir.join(CHECKSUMS_SIGNATURE_ASSET);
            download_asset(&signature_asset.download_url, &signature_path)?;
            let signature = std::fs::read_to_string(&signature_path)?;
            verify_minisign(public_key, checksums_text.as_bytes(), &signature)?;
        } else {
            tracing::warn!("Update signing key not configured, relying on checksums and TLS only");
        }
        verify_sha256(&archive_path, &asset.name, &checksums_text)
    })();
    if let Err(error) = verification {
        if let Err(remove_error) = std::fs::remove_dir_all(&download_dir) {
            tracing::warn!("Failed to remove rejected download: {remove_error}");
        }
        return Err(error.context("Downloaded update failed verification"));
    }

    let ready = match executable_in_asset {
        Some(executable) => {
            extract_executable(&archive_path, &download_dir.join("extracted"), executable)?
        }
        None => archive_path,
    };
    if let Some(staged_dir) = staged.parent() {
        std::fs::create_dir_all(staged_dir)?;
    }
    std::fs::rename(&ready, &staged)?;
    if let Err(error) = std::fs::remove_dir_all(&download_dir) {
        tracing::warn!("Failed to remove update download directory: {error}");
    }
    std::fs::write(digest_path(&staged), sha256_of_file(&staged)?)?;

    tracing::info!("Update {} staged", release.version);
    Ok(staged)
}

/// A bare executable is copied under the file name of the requested path,
/// an archive member keeps its full path.
pub(crate) fn extract_executable(
    archive_path: &Path,
    extract_dir: &Path,
    executable_in_asset: &str,
) -> anyhow::Result<PathBuf> {
    // self_update creates the directory only for a bare executable, and tar
    // refuses to unpack into one that does not exist yet, as it canonicalizes
    // it to check that every member lands inside.
    std::fs::create_dir_all(extract_dir)?;
    self_update::Extract::from_source(archive_path)
        .extract_file(extract_dir, executable_in_asset)?;
    [
        extract_dir.join(executable_in_asset),
        extract_dir.join(
            Path::new(executable_in_asset)
                .file_name()
                .context("Release executable path has no file name")?,
        ),
    ]
    .into_iter()
    .find(|path| path.is_file())
    .context("Downloaded release does not contain the executable")
}

fn download_asset(url: &str, destination: &Path) -> anyhow::Result<()> {
    let mut file = std::fs::File::create(destination)?;
    let mut download = self_update::Download::from_url(url);
    download.set_header(reqwest::header::ACCEPT, "application/octet-stream".parse()?);
    download.show_progress(false);
    download.download_to(&mut file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_is_extracted_from_a_nested_archive_member() {
        let directory =
            std::env::temp_dir().join(format!("app-update-extract-test-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("create temp dir");
        let archive_path = directory.join("app-macos-arm64.tar.gz");
        let member = "App.app/Contents/MacOS/App";
        {
            let file = std::fs::File::create(&archive_path).expect("create archive");
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let contents = b"executable";
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, member, &contents[..])
                .expect("append member");
            builder
                .into_inner()
                .and_then(|encoder| encoder.finish())
                .expect("finish archive");
        }

        let extracted = extract_executable(
            &archive_path,
            &directory.join("download").join("extracted"),
            member,
        )
        .expect("extract executable");

        assert_eq!(
            std::fs::read(extracted).expect("read executable"),
            b"executable"
        );
        std::fs::remove_dir_all(&directory).expect("remove temp dir");
    }

    #[test]
    fn nix_store_installs_are_left_to_nix() {
        assert!(is_nix_store_path(Path::new(
            "/nix/store/abc-broquest-0.1.15/bin/broquest"
        )));
        assert!(!is_nix_store_path(Path::new("/usr/bin/broquest")));
        assert!(!is_nix_store_path(Path::new("/home/me/nix/store/broquest")));
    }

    #[test]
    fn digest_sits_beside_the_staged_file() {
        assert_eq!(
            digest_path(Path::new("/u/0.1.16/app_0.1.16_amd64.deb")),
            Path::new("/u/0.1.16/app_0.1.16_amd64.deb.sha256")
        );
    }
}

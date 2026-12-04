//! Broquest's settings for the `app-update` crate, which does the checking,
//! the dialog and the installing.

use crate::app_settings::AppSettings;
use app_update::{PortableAsset, UpdateConfig, UpdateStrings};
use gpui::App;
use std::time::Duration;

/// The minisign public key releases are signed with. The secret half is the
/// `MINISIGN_SECRET_KEY` repository secret, which the release workflow signs
/// `SHA256SUMS` with (see `script/generate-update-key.sh`). The workflow reads
/// this line, so keep its form.
const UPDATE_PUBLIC_KEY: Option<&str> =
    Some("RWTw5QZHMdaXJeK+RkjKnGxEpQKHVWXqsA3o3Poy75et7vFbMJhMtAW9");

/// The release asset built for this platform and the path of the executable
/// inside it, as produced by `.github/workflows/build-and-package.yml`.
fn portable_asset() -> Option<PortableAsset> {
    let (name, executable) = if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        ("broquest-linux-x86_64", "broquest")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        ("broquest-windows-x86_64.exe", "broquest.exe")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        (
            "broquest-macos-arm64.tar.gz",
            "Broquest.app/Contents/MacOS/Broquest",
        )
    } else {
        return None;
    };
    Some(PortableAsset { name, executable })
}

pub fn init(cx: &mut App) {
    app_update::init(
        UpdateConfig {
            app_name: "Broquest".into(),
            data_dir_name: "broquest",
            executable_name: "broquest",
            github_owner: "zanmato",
            github_repo: "broquest",
            current_version: env!("CARGO_PKG_VERSION"),
            public_key: UPDATE_PUBLIC_KEY,
            portable_asset: portable_asset(),
            // script/package-deb builds broquest_{version}_amd64.deb.
            deb_package: Some("broquest"),
            force_env: "BROQUEST_FORCE_UPDATE",
            check_interval: Duration::from_secs(60 * 60),
            enabled: |cx| AppSettings::global(cx).settings.general.check_for_updates,
            strings: UpdateStrings::default(),
        },
        cx,
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn embedded_public_key_parses() {
        if let Some(public_key) = super::UPDATE_PUBLIC_KEY {
            minisign_verify::PublicKey::from_base64(public_key)
                .expect("UPDATE_PUBLIC_KEY should be a minisign public key");
        }
    }
}

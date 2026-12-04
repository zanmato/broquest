//! Checks a downloaded asset against the release's `SHA256SUMS`, and that file
//! against its minisign signature.

use anyhow::Context as _;
use std::path::Path;

/// Release assets the workflow publishes next to the binaries: the SHA-256 of
/// every asset, and a minisign signature over that file.
pub(crate) const CHECKSUMS_ASSET: &str = "SHA256SUMS";
pub(crate) const CHECKSUMS_SIGNATURE_ASSET: &str = "SHA256SUMS.minisig";

pub(crate) fn sha256_of_file(path: &Path) -> anyhow::Result<String> {
    use sha2::Digest as _;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

/// Checks `path` against the `sha256sum`-format line for `asset_name`.
pub(crate) fn verify_sha256(path: &Path, asset_name: &str, checksums: &str) -> anyhow::Result<()> {
    let expected = checksums
        .lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let digest = parts.next()?;
            let name = parts.next()?.trim_start_matches('*');
            (name == asset_name).then(|| digest.to_ascii_lowercase())
        })
        .with_context(|| format!("{CHECKSUMS_ASSET} has no entry for {asset_name}"))?;
    let actual = sha256_of_file(path)?;
    anyhow::ensure!(
        actual == expected,
        "SHA-256 mismatch for {asset_name}: expected {expected}, got {actual}"
    );
    Ok(())
}

pub(crate) fn verify_minisign(
    public_key: &str,
    message: &[u8],
    signature: &str,
) -> anyhow::Result<()> {
    let public_key = minisign_verify::PublicKey::from_base64(public_key)
        .context("Embedded update public key is malformed")?;
    let signature =
        minisign_verify::Signature::decode(signature).context("Release signature is malformed")?;
    public_key
        .verify(message, &signature, false)
        .context("Release signature does not verify against the embedded key")
}

#[cfg(test)]
mod tests {
    use super::*;

    // A throwaway key pair made for this test, not a release key.
    const TEST_PUBLIC_KEY: &str = "RWSuP7TLTlfXLIwvb3Ojg/ZI+g2/fXCh+k87Xwq6gKZ5En2r4pCpPrCZ";
    const TEST_CHECKSUMS: &str = "abc  file\n";
    const TEST_SIGNATURE: &str = "untrusted comment: signature from minisign secret key
RUSuP7TLTlfXLMbHaCt8CBuWVm88JdB+bbtplOR4t7l6bmUjC2sSMb5o0XkolEKyWloUJiVzo61giuxhBDLpEk1kxENxgV8ADQg=
trusted comment: timestamp:1791535679\tfile:SHA256SUMS\thashed
Pdfw32iU8mDa1Y1lt1/n44v5SxpwEAVjKpuw1FmMPw9GT0oti5Qc/7fZgkKkU5VuX78mPJF1tv5x7q53zFMmDw==
";

    #[test]
    fn minisign_accepts_only_the_signed_checksums() {
        verify_minisign(TEST_PUBLIC_KEY, TEST_CHECKSUMS.as_bytes(), TEST_SIGNATURE)
            .expect("signature made by minisign -S should verify");
        assert!(verify_minisign(TEST_PUBLIC_KEY, b"abd  file\n", TEST_SIGNATURE).is_err());
    }

    #[test]
    fn sha256_must_match_the_entry_for_the_asset() {
        let path = std::env::temp_dir().join(format!("app-update-test-{}", std::process::id()));
        std::fs::write(&path, b"hello").expect("write asset");
        let digest = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

        verify_sha256(&path, "asset", &format!("{digest}  asset\n")).expect("matching digest");
        assert!(verify_sha256(&path, "asset", &format!("{digest}  other\n")).is_err());
        assert!(verify_sha256(&path, "asset", &format!("{}  asset\n", "0".repeat(64))).is_err());
        std::fs::remove_file(&path).expect("remove asset");
    }
}

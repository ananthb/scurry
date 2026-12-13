//! Firmware updates: finding a release, and pushing an image to the dongle.
//!
//! Split out of the binary because the tray needs every part of it too, and a
//! second implementation of "which release is newer" is a second thing to get
//! wrong.
//!
//! The transfer itself is deliberately dull. Each chunk is acknowledged before
//! the next goes out, which halves the theoretical throughput and is what makes
//! it safe: the dongle writes to flash as the bytes arrive, and a controller
//! that does not wait will outrun it and overflow a reassembly buffer that has
//! no allocator to grow. Over the cable the whole image takes a few seconds
//! anyway.

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use scurry_proto::{ack, kind, FirmwareInfo, OtaBegin, OtaStatus, OTA_CHUNK_MAX};
use sha2::{Digest, Sha256};

/// Where releases come from. The repository is baked in rather than
/// configurable: an update source that can be pointed elsewhere by a config
/// file is a way to install firmware from anywhere, which is exactly the thing
/// the dongle's authorisation rules exist to prevent.
const RELEASES_API: &str = "https://api.github.com/repos/ananthb/scurry/releases/latest";

/// The asset a dongle takes. Only the app image is published: an update writes
/// the inactive app slot and nothing else.
pub const FIRMWARE_ASSET: &str = "scurry-dongle-esp32c3.bin";

/// GitHub rejects requests without one.
const USER_AGENT: &str = concat!("scurry-ctl/", env!("CARGO_PKG_VERSION"));

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Keyless cosign identity regexp and OIDC issuer for GitHub Actions releases.
const COSIGN_IDENTITY_REGEXP: &str = "https://github.com/ananthb/scurry/.*";
const COSIGN_OIDC_ISSUER: &str = "https://token.actions.githubusercontent.com";

/// What the update needs from a link to the dongle.
///
/// A trait rather than a concrete type because the same transfer runs over the
/// cable, over BLE, and through the running app's control socket, and none of
/// those three know about each other.
pub trait Link {
    /// Send a request and return the payload of the reply, which must be of
    /// kind `want`.
    fn request(&mut self, kind: u8, payload: &[u8], want: u8) -> Result<Vec<u8>>;
}

/// A release, reduced to the parts that matter here.
#[derive(Debug, Clone)]
pub struct Release {
    pub tag: String,
    pub firmware_url: String,
    /// The merged image that provisions a blank board. Absent on releases
    /// that predate it.
    pub factory_url: Option<String>,
    /// URL of the signed checksum manifest, when the release has one.
    pub checksums_url: Option<String>,
    /// URL of the detached cosign signature over `SHA256SUMS`, when present.
    pub checksums_sig_url: Option<String>,
    /// URL of the cosign signing certificate for `SHA256SUMS`, when present.
    pub checksums_pem_url: Option<String>,
}

/// Ask GitHub what the latest release is.
pub fn latest_release() -> Result<Release> {
    let body: serde_json::Value = ureq::AgentBuilder::new()
        .timeout(HTTP_TIMEOUT)
        .user_agent(USER_AGENT)
        .build()
        .get(RELEASES_API)
        .call()
        .context("asking GitHub for the latest release")?
        .into_json()
        .context("the release listing was not JSON")?;

    let tag = body["tag_name"]
        .as_str()
        .ok_or_else(|| anyhow!("the release has no tag"))?
        .to_string();

    let assets = body["assets"]
        .as_array()
        .ok_or_else(|| anyhow!("the release lists no assets"))?;

    let find = |name: &str| -> Option<String> {
        assets.iter().find_map(|a| {
            (a["name"].as_str()? == name)
                .then(|| a["browser_download_url"].as_str())?
                .map(str::to_string)
        })
    };

    let firmware_url = find(FIRMWARE_ASSET).ok_or_else(|| {
        anyhow!("release {tag} has no {FIRMWARE_ASSET}; it predates firmware updates")
    })?;

    Ok(Release {
        tag,
        firmware_url,
        factory_url: find(crate::provision::FACTORY_ASSET),
        checksums_url: find("SHA256SUMS"),
        checksums_sig_url: find("SHA256SUMS.sig"),
        checksums_pem_url: find("SHA256SUMS.pem"),
    })
}

fn get(url: &str) -> Result<Vec<u8>> {
    let resp = ureq::AgentBuilder::new()
        .timeout(HTTP_TIMEOUT)
        .user_agent(USER_AGENT)
        .build()
        .get(url)
        .call()
        .with_context(|| format!("fetching {url}"))?;
    let mut buf = Vec::new();
    resp.into_reader()
        .read_to_end(&mut buf)
        .with_context(|| format!("reading {url}"))?;
    Ok(buf)
}

/// Download a release's firmware, verifying it against the release's required
/// `SHA256SUMS` manifest and, when `cosign` is installed and the release
/// includes `SHA256SUMS.sig` and `SHA256SUMS.pem`, verifying the keyless
/// cosign signature over the manifest.
pub fn download_firmware(release: &Release) -> Result<Vec<u8>> {
    download_asset(release, FIRMWARE_ASSET, &release.firmware_url)
}

/// Download the merged image that provisions a blank board, checked the same
/// way.
pub fn download_factory(release: &Release) -> Result<Vec<u8>> {
    let url = release.factory_url.as_ref().ok_or_else(|| {
        anyhow!(
            "release {} has no {}; it predates provisioning from the app",
            release.tag,
            crate::provision::FACTORY_ASSET
        )
    })?;
    download_asset(release, crate::provision::FACTORY_ASSET, url)
}

fn require_checksums_url<'a>(release: &'a Release, name: &str) -> Result<&'a str> {
    release.checksums_url.as_deref().ok_or_else(|| {
        anyhow!(
            "release {} has no SHA256SUMS manifest; refusing unverified download of {name}",
            release.tag
        )
    })
}

fn parse_checksum(manifest: &str, name: &str) -> Result<String> {
    manifest
        .lines()
        .find_map(|l| {
            let (sum, got) = l.split_once("  ")?;
            let sum = sum.trim();
            (got.trim() == name && !sum.is_empty()).then(|| sum.to_ascii_lowercase())
        })
        .ok_or_else(|| anyhow!("SHA256SUMS does not mention {name}"))
}

fn verify_sha256(manifest: &[u8], name: &str, image: &[u8]) -> Result<()> {
    let manifest = std::str::from_utf8(manifest).context("SHA256SUMS is not valid UTF-8")?;
    let want = parse_checksum(manifest, name)?;
    let got = hex(&Sha256::digest(image));
    if got != want {
        bail!("the downloaded {name} does not match the release checksum:\n  expected {want}\n  got      {got}");
    }
    Ok(())
}

/// RAII guard that removes a temporary directory when dropped.
struct TempDirGuard(std::path::PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self> {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating temp dir {}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn find_in_path(bin: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(bin))
        .find(|p| is_executable_file(p))
}

#[cfg(unix)]
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &std::path::Path) -> bool {
    path.is_file()
}

fn verify_cosign(sums: &[u8], sig: &[u8], pem: &[u8]) -> Result<()> {
    verify_cosign_with(std::ffi::OsStr::new("cosign"), sums, sig, pem)
}

fn verify_cosign_with(bin: &std::ffi::OsStr, sums: &[u8], sig: &[u8], pem: &[u8]) -> Result<()> {
    let tmp = TempDirGuard::new("scurry-cosign")?;
    let sums_path = tmp.path().join("SHA256SUMS");
    let sig_path = tmp.path().join("SHA256SUMS.sig");
    let pem_path = tmp.path().join("SHA256SUMS.pem");

    std::fs::write(&sums_path, sums).context("writing SHA256SUMS for cosign verification")?;
    std::fs::write(&sig_path, sig).context("writing SHA256SUMS.sig for cosign verification")?;
    std::fs::write(&pem_path, pem).context("writing SHA256SUMS.pem for cosign verification")?;

    let output = std::process::Command::new(bin)
        .args(["verify-blob", "--certificate"])
        .arg(&pem_path)
        .arg("--signature")
        .arg(&sig_path)
        .args([
            "--certificate-identity-regexp",
            COSIGN_IDENTITY_REGEXP,
            "--certificate-oidc-issuer",
            COSIGN_OIDC_ISSUER,
        ])
        .arg(&sums_path)
        .output()
        .with_context(|| format!("running {}", bin.to_string_lossy()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        if detail.is_empty() {
            bail!(
                "cosign signature verification failed (exit status {})",
                output.status
            );
        }
        bail!("cosign signature verification failed: {detail}");
    }
    Ok(())
}

fn download_asset(release: &Release, name: &str, url: &str) -> Result<Vec<u8>> {
    let sums_url = require_checksums_url(release, name)?;
    let manifest = get(sums_url)?;
    let image = get(url)?;

    verify_sha256(&manifest, name, &image)?;

    if let (Some(sig_url), Some(pem_url)) = (&release.checksums_sig_url, &release.checksums_pem_url)
    {
        if find_in_path("cosign").is_some() {
            let sig = get(sig_url)?;
            let pem = get(pem_url)?;
            verify_cosign(&manifest, &sig, &pem)?;
        } else {
            eprintln!(
                "note: SHA-256 matched for {name}; skipping keyless signature verification \
                 because `cosign` is not installed"
            );
        }
    }

    Ok(image)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Compare two version strings the way a person would.
///
/// Dotted numbers, compared numerically, so 0.10.0 sorts after 0.9.0 where a
/// string comparison would put it before. A leading `v` is ignored because the
/// tag has one and the firmware's own version string may not. Anything that
/// does not parse compares as equal, which makes an unrecognised version
/// report "different" rather than confidently wrong.
fn version_parts(v: &str) -> Vec<u64> {
    v.trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse().ok())
        .collect()
}

/// True when `candidate` is a strictly later version than `running`.
pub fn is_newer(candidate: &str, running: &str) -> bool {
    let (a, b) = (version_parts(candidate), version_parts(running));
    if a.is_empty() || b.is_empty() {
        return false;
    }
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (
            a.get(i).copied().unwrap_or(0),
            b.get(i).copied().unwrap_or(0),
        );
        if x != y {
            return x > y;
        }
    }
    false
}

/// Ask the dongle what it is running.
pub fn firmware_info(link: &mut dyn Link) -> Result<FirmwareInfo> {
    let payload = link
        .request(kind::GET_FIRMWARE, &[], kind::FIRMWARE)
        .context("asking the dongle what firmware it runs")?;
    FirmwareInfo::decode(&payload).ok_or_else(|| anyhow!("the firmware reply was too short"))
}

/// Push an image and reboot into it.
///
/// `progress` is called with (bytes sent, total) as the transfer proceeds.
pub fn flash(link: &mut dyn Link, image: &[u8], progress: &mut dyn FnMut(u32, u32)) -> Result<()> {
    if image.is_empty() {
        bail!("the firmware image is empty");
    }
    // ESP-IDF app images start with 0xE9. Catching this here turns "you handed
    // me the bootloader, or a zip, or an HTML error page that a proxy served
    // instead of the file" into a sentence, rather than a flash erase followed
    // by a digest mismatch a minute later.
    if image[0] != 0xE9 {
        bail!(
            "that does not look like an ESP32 app image (first byte {:#04x}, expected 0xe9)",
            image[0]
        );
    }

    let total = image.len() as u32;
    let digest = Sha256::digest(image);

    let begin = OtaBegin {
        len: total,
        sha256: digest.into(),
    };
    let mut buf = [0u8; OtaBegin::WIRE_LEN];
    begin.encode_into(&mut buf);

    let ack = link
        .request(kind::OTA_BEGIN, &buf, kind::ACK)
        .context("starting the update")?;
    check_ack(&ack, "the dongle refused the image")?;

    let mut sent = 0usize;
    let mut chunk = vec![0u8; 4 + OTA_CHUNK_MAX];
    while sent < image.len() {
        let n = OTA_CHUNK_MAX.min(image.len() - sent);
        let used =
            scurry_proto::OtaChunk::encode_into(sent as u32, &image[sent..sent + n], &mut chunk);

        // The reply is the flow control: the next chunk does not go out until
        // this one is on flash.
        let reply = link
            .request(kind::OTA_DATA, &chunk[..used], kind::OTA_STATUS)
            .map_err(|e| abort_and(link, e))
            .with_context(|| format!("sending bytes {sent}..{}", sent + n))?;

        let status = OtaStatus::decode(&reply)
            .ok_or_else(|| anyhow!("the dongle's progress reply was too short"))?;

        sent += n;
        if status.received != sent as u32 {
            abort(link);
            bail!(
                "the dongle has {} bytes but {sent} were sent; the transfer is out of step",
                status.received
            );
        }
        progress(sent as u32, total);
    }

    let ack = link
        .request(kind::OTA_END, &[], kind::ACK)
        .context("finishing the update")?;
    check_ack(&ack, "the dongle rejected the completed image")?;
    Ok(())
}

/// Tell the dongle to forget a transfer we are abandoning, so the next attempt
/// is not refused for arriving in the middle of this one. Best effort: the
/// error being reported is the one worth keeping.
fn abort(link: &mut dyn Link) {
    let _ = link.request(kind::OTA_ABORT, &[], kind::ACK);
}

fn abort_and(link: &mut dyn Link, e: anyhow::Error) -> anyhow::Error {
    abort(link);
    e
}

fn check_ack(payload: &[u8], what: &str) -> Result<()> {
    match payload.first().copied() {
        Some(ack::OK) => Ok(()),
        Some(ack::NOT_PERMITTED) => bail!(
            "{what}: not authorised. Firmware may be written over the cable, or by a \
             controller that has already been authorised -- press the dongle's button \
             three times and pair, or use the cable."
        ),
        Some(ack::OTA_FAILED) => {
            bail!("{what}: the update failed. The dongle is still running the old firmware.")
        }
        Some(ack::BAD_REQUEST) => bail!(
            "{what}: the dongle did not understand the request. Firmware older than \
             this tool cannot be updated over the wire -- use the cable and idf.py once, \
             and afterwards this will work."
        ),
        Some(other) => bail!("{what}: the dongle answered with code {other}"),
        None => bail!("{what}: the dongle sent an empty acknowledgement"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically_not_lexically() {
        assert!(is_newer("v0.10.0", "v0.9.0"));
        assert!(!is_newer("v0.9.0", "v0.10.0"));
        assert!(is_newer("0.2.0", "v0.1.9"));
        assert!(!is_newer("v0.1.0", "v0.1.0"));
    }

    #[test]
    fn a_longer_version_is_newer_only_if_the_extra_part_is_nonzero() {
        assert!(is_newer("v1.0.1", "v1.0"));
        assert!(!is_newer("v1.0.0", "v1.0"));
    }

    /// An unparseable version must not be reported as an upgrade. A dongle
    /// built from an untagged tree reports a bare commit hash, and offering to
    /// "update" it every time the tray polls would be a permanent nag.
    #[test]
    fn unparseable_versions_are_never_newer() {
        assert!(!is_newer("v0.2.0", "g1a2b3c4"));
        assert!(!is_newer("dirty", "v0.1.0"));
    }

    struct MockLink {
        begin_ack: u8,
        end_ack: u8,
        fail_chunk_at: Option<u32>,
        received: Vec<u8>,
        aborted: bool,
        expected_len: u32,
        expected_sha: [u8; 32],
    }

    impl MockLink {
        fn ok() -> Self {
            Self {
                begin_ack: ack::OK,
                end_ack: ack::OK,
                fail_chunk_at: None,
                received: Vec::new(),
                aborted: false,
                expected_len: 0,
                expected_sha: [0; 32],
            }
        }
    }

    impl Link for MockLink {
        fn request(&mut self, req_kind: u8, payload: &[u8], want: u8) -> Result<Vec<u8>> {
            match req_kind {
                kind::OTA_BEGIN => {
                    assert_eq!(want, kind::ACK);
                    let begin = OtaBegin::decode(payload).expect("valid OtaBegin");
                    self.expected_len = begin.len;
                    self.expected_sha = begin.sha256;
                    Ok(vec![self.begin_ack])
                }
                kind::OTA_DATA => {
                    assert_eq!(want, kind::OTA_STATUS);
                    let (offset, data) =
                        scurry_proto::OtaChunk::decode(payload).expect("valid OtaChunk");
                    if self.fail_chunk_at == Some(offset) {
                        bail!("not authorised");
                    }
                    assert_eq!(offset as usize, self.received.len());
                    self.received.extend_from_slice(data);
                    let st = OtaStatus {
                        received: self.received.len() as u32,
                        state: scurry_proto::ota_state::RECEIVING,
                    };
                    let mut out = vec![0u8; OtaStatus::WIRE_LEN];
                    st.encode_into(&mut out);
                    Ok(out)
                }
                kind::OTA_END => {
                    assert_eq!(want, kind::ACK);
                    Ok(vec![self.end_ack])
                }
                kind::OTA_ABORT => {
                    assert_eq!(want, kind::ACK);
                    self.aborted = true;
                    Ok(vec![ack::OK])
                }
                other => bail!("unexpected request kind {other:#04x}"),
            }
        }
    }

    #[test]
    fn flash_happy_path_transfers_multi_chunk_image() {
        let mut image = vec![0x42u8; OTA_CHUNK_MAX * 2 + 17];
        image[0] = 0xE9;
        let mut link = MockLink::ok();
        let mut steps = Vec::new();

        flash(&mut link, &image, &mut |sent, total| {
            steps.push((sent, total));
        })
        .unwrap();

        assert_eq!(link.received, image);
        assert_eq!(link.expected_len, image.len() as u32);
        assert_eq!(link.expected_sha, <[u8; 32]>::from(Sha256::digest(&image)));
        assert!(!link.aborted);
        assert_eq!(steps.len(), 3);
        assert_eq!(
            steps.last().copied(),
            Some((image.len() as u32, image.len() as u32))
        );
    }

    #[test]
    fn flash_reports_ack_errors_and_aborts_on_chunk_failure() {
        let mut image = vec![0x11u8; OTA_CHUNK_MAX + 10];
        image[0] = 0xE9;

        // Refused at OTA_BEGIN
        let mut link = MockLink::ok();
        link.begin_ack = ack::NOT_PERMITTED;
        let err = flash(&mut link, &image, &mut |_, _| {}).unwrap_err();
        assert!(format!("{err:#}").contains("not authorised"), "{err:#}");

        // Failure mid-transfer sends OTA_ABORT
        let mut link = MockLink::ok();
        link.fail_chunk_at = Some(OTA_CHUNK_MAX as u32);
        let err = flash(&mut link, &image, &mut |_, _| {}).unwrap_err();
        assert!(link.aborted, "mid-transfer error must send OTA_ABORT");
        assert!(format!("{err:#}").contains("not authorised"), "{err:#}");

        // Refused at OTA_END
        let mut link = MockLink::ok();
        link.end_ack = ack::OTA_FAILED;
        let err = flash(&mut link, &image, &mut |_, _| {}).unwrap_err();
        assert!(format!("{err:#}").contains("update failed"), "{err:#}");

        // Non-ESP32 image rejected before touching the link
        let mut link = MockLink::ok();
        assert!(flash(&mut link, b"not-esp32", &mut |_, _| {}).is_err());
        assert_eq!(link.expected_len, 0);
    }

    #[test]
    fn missing_checksums_manifest_is_rejected() {
        let rel = Release {
            tag: "v0.1.0".into(),
            firmware_url: "https://example.invalid/firmware.bin".into(),
            factory_url: None,
            checksums_url: None,
            checksums_sig_url: None,
            checksums_pem_url: None,
        };
        let err = require_checksums_url(&rel, FIRMWARE_ASSET).unwrap_err();
        assert!(format!("{err:#}").contains("SHA256SUMS"), "{err:#}");
    }

    #[test]
    fn verify_sha256_enforces_entry_and_digest() {
        let image = b"firmware-bytes";
        let good_hash = hex(&Sha256::digest(image));
        let manifest = format!("{good_hash}  {FIRMWARE_ASSET}\n0000  other.bin\n");

        // Valid hash passes.
        verify_sha256(manifest.as_bytes(), FIRMWARE_ASSET, image).unwrap();

        // Uppercase hex in manifest also passes.
        let upper_manifest = format!("{}  {FIRMWARE_ASSET}\n", good_hash.to_ascii_uppercase());
        verify_sha256(upper_manifest.as_bytes(), FIRMWARE_ASSET, image).unwrap();

        // Missing entry fails.
        let err = verify_sha256(manifest.as_bytes(), "missing.bin", image).unwrap_err();
        assert!(format!("{err:#}").contains("does not mention"), "{err:#}");

        // Mismatched hash fails.
        let err = verify_sha256(manifest.as_bytes(), FIRMWARE_ASSET, b"tampered").unwrap_err();
        assert!(
            format!("{err:#}").contains("does not match the release checksum"),
            "{err:#}"
        );
    }

    #[test]
    fn verify_cosign_reports_failure_and_cleans_up_temp_dir() {
        // Non-existent binary reports an error.
        let err = verify_cosign_with(
            std::ffi::OsStr::new("scurry-definitely-missing-cosign-bin"),
            b"sums",
            b"sig",
            b"pem",
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("scurry-definitely-missing-cosign-bin"),
            "{err:#}"
        );

        // Failing exit status reports a clear verification error.
        let err =
            verify_cosign_with(std::ffi::OsStr::new("false"), b"sums", b"sig", b"pem").unwrap_err();
        assert!(
            format!("{err:#}").contains("cosign signature verification failed"),
            "{err:#}"
        );

        // Succeeding command returns Ok.
        verify_cosign_with(std::ffi::OsStr::new("true"), b"sums", b"sig", b"pem").unwrap();

        // TempDirGuard removes its directory on drop.
        let path = {
            let guard = TempDirGuard::new("scurry-cosign-test").unwrap();
            let p = guard.path().to_path_buf();
            std::fs::write(p.join("probe"), b"ok").unwrap();
            assert!(p.exists());
            p
        };
        assert!(!path.exists(), "TempDirGuard must clean up on drop");
    }
}

//! Self-update from this fork's own GitHub releases (`rzbdz/nyaterm-boardlab`).
//!
//! The upstream updater talks to `downloads.nyaterm.app` with a signed
//! manifest, which this fork does not publish. This module is the fork's own
//! channel: it asks the GitHub API for the newest release tag, compares it to
//! this build, and (on Windows, portable build first) downloads that release's
//! `NyaTerm_<version>_windows_x64_portable.zip`, extracts the program files over
//! the running install and restarts — the ordinary desktop-client pattern
//! (installer download + relaunch), with no shell and no elevation needed for a
//! portable install.
//!
//! Deliberately narrow in this first version:
//! * Windows only (the installed setup uses a helper elsewhere; the portable zip
//!   update is the one that needs no code signing or installer plumbing).
//! * No signature check: the release is fetched over HTTPS from the repository
//!   owner's own releases. A checksum file in the release, when present, is
//!   verified; its absence is reported, not fatal.
//! * A ready-to-install update is staged and applied by a small helper process,
//!   so the running `.exe` is never overwritten while it executes.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The repository this build updates from.
pub const RELEASE_REPO: &str = "rzbdz/nyaterm-boardlab";
const RELEASE_API: &str = "https://api.github.com/repos/rzbdz/nyaterm-boardlab/releases/latest";
const RELEASE_PAGE: &str = "https://github.com/rzbdz/nyaterm-boardlab/releases";

/// A GitHub release, as this module needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkRelease {
    pub tag: String,
    pub version: String,
    pub notes: Option<String>,
    pub assets: Vec<ForkAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkAsset {
    pub name: String,
    pub download_url: String,
    pub size: u64,
}

/// The newest release of the fork, when it is newer than `current_version`.
///
/// `current_version` is `CARGO_PKG_VERSION` (e.g. `2.1.0`); a release tag is
/// `v2.1.1` or `2.1.1` (a `-something` pre-release suffix makes it older than
/// the same plain version, and is never offered over a plain one).
pub fn check(current_version: &str) -> Result<Option<ForkRelease>, String> {
    let client = reqwest_client()?;
    let body = client
        .get(RELEASE_API)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", user_agent())
        .send()
        .map_err(|error| format!("连不上 GitHub releases：{error}"))?;
    let status = body.status();
    if !status.is_success() {
        return Err(format!("GitHub releases 返回 {status}"));
    }
    let text = body
        .text()
        .map_err(|error| format!("读 GitHub releases 失败：{error}"))?;
    let release = parse_release(&text)?;
    Ok(is_newer(&release.version, current_version).then_some(release))
}

/// The asset this platform installs: the x64 portable zip on Windows, nothing
/// elsewhere in this version.
pub fn platform_asset(release: &ForkRelease) -> Option<&ForkAsset> {
    if !cfg!(target_os = "windows") {
        return None;
    }
    let wanted = format!("NyaTerm_{}_windows_x64_portable.zip", release.version);
    release
        .assets
        .iter()
        .find(|asset| asset.name == wanted)
        .or_else(|| {
            release
                .assets
                .iter()
                .find(|asset| asset.name.contains("_windows_x64_portable.zip"))
        })
}

/// Download the platform asset into `dir`, check it against the size the release
/// reports, and return the archive path. The release's `SHA256SUMS` is checked
/// separately by [`verify_checksum`], because it is a second download.
pub fn download(asset: &ForkAsset, dir: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("建更新目录失败：{error}"))?;
    let archive = dir.join(&asset.name);
    let client = reqwest_client()?;
    let mut response = client
        .get(&asset.download_url)
        .header("User-Agent", user_agent())
        .send()
        .map_err(|error| format!("下载 {} 失败：{error}", asset.name))?;
    if !response.status().is_success() {
        return Err(format!("下载 {} 返回 {}", asset.name, response.status()));
    }
    let mut file = std::fs::File::create(&archive)
        .map_err(|error| format!("建 {} 失败：{error}", archive.display()))?;
    let mut written = 0u64;
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        let read = response
            .read(&mut buffer)
            .map_err(|error| format!("下载 {} 中断：{error}", asset.name))?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read])
            .map_err(|error| format!("写 {} 失败：{error}", archive.display()))?;
        written += read as u64;
    }
    if written == 0 {
        return Err(format!("{} 下载下来是空的", asset.name));
    }
    file.flush().ok();
    if asset.size != 0 && written != asset.size {
        return Err(format!(
            "{} 只下载了 {written} 字节，release 说是 {}",
            asset.name, asset.size
        ));
    }
    Ok(archive)
}

/// The release's `SHA256SUMS` text, when the release carries that asset.
/// `Ok(None)` means this release publishes no checksums at all.
pub fn fetch_checksums(release: &ForkRelease) -> Result<Option<String>, String> {
    let Some(asset) = release.assets.iter().find(|asset| asset.name == "SHA256SUMS") else {
        return Ok(None);
    };
    let client = reqwest_client()?;
    let response = client
        .get(&asset.download_url)
        .header("User-Agent", user_agent())
        .send()
        .map_err(|error| format!("下载 SHA256SUMS 失败：{error}"))?;
    if !response.status().is_success() {
        return Err(format!("下载 SHA256SUMS 返回 {}", response.status()));
    }
    let text = response
        .text()
        .map_err(|error| format!("读 SHA256SUMS 失败：{error}"))?;
    Ok(Some(text))
}

/// The `SHA256SUMS` entry for `name` in a release's checksum file, when the
/// release carries one. The format is `<64 hex>  <file name>` per line, as the
/// release scripts write it.
pub fn checksum_for(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (digest, file) = line.split_once("  ")?;
        let digest = digest.trim();
        (file.trim() == name
            && digest.len() == 64
            && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| digest.to_ascii_lowercase())
    })
}

/// Check a downloaded archive against the digest the release published. A
/// mismatch means the bytes on disk are not the ones the release names; nothing
/// should be installed from them.
pub fn verify_checksum(archive: &Path, expected: &str) -> Result<(), String> {
    use sha2::Digest as _;
    let mut file = std::fs::File::open(archive)
        .map_err(|error| format!("打开下载的更新包失败：{error}"))?;
    let mut hasher = sha2::Sha256::new();
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("读下载的更新包失败：{error}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let actual = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    if actual != expected.to_ascii_lowercase() {
        return Err(format!(
            "更新包校验不符：release 说 {expected}，实际 {actual}"
        ));
    }
    Ok(())
}

/// Extract the program files of the portable zip over `install_dir`, leaving the
/// user's data directory (the layout's `data` placeholder) alone. Files being
/// replaced are renamed to `<name>.old` first, because a running `.exe` cannot be
/// overwritten but can be renamed.
pub fn stage_over(archive: &Path, install_dir: &Path) -> Result<(), String> {
    let layout = nyaterm_core::packaging::portable::windows_portable_layout();
    let allowed: std::collections::BTreeSet<String> = layout
        .files(nyaterm_core::updater::UpdateArchitecture::X86_64)
        .into_iter()
        .map(|name| name.to_string())
        .collect();
    let data_dir = layout.data_directory().to_string();
    let file = std::fs::File::open(archive).map_err(|error| format!("打开更新包失败：{error}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|error| format!("更新包不是 zip：{error}"))?;
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .map_err(|error| format!("读更新包失败：{error}"))?;
        let name = entry.name().trim_end_matches('/').to_string();
        // The zip has a root folder (`NyaTerm-portable/…`); the installed tree is that
        // folder's contents.
        // `root` is either a folder the zip wraps everything in or the entry the
        // install directory is itself (the packager's choice); both layouts exist
        // in the wild.
        let relative = match name.strip_prefix(&format!("{}/", layout.root)) {
            Some(rest) => rest.to_string(),
            None if name == layout.root => String::new(),
            None => name.clone(),
        };
        if relative.is_empty()
            || relative.split('/').any(|part| part.is_empty() || part == "." || part == ".." || part.contains(['\\', ':']))
        {
            continue;
        }
        if relative.starts_with(&format!("{data_dir}/")) {
            continue;
        }
        if !allowed.contains(&relative) {
            continue;
        }
        let target = install_dir.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("建 {} 失败：{error}", parent.display()))?;
        }
        if target.exists() {
            // `NyaTerm.exe` → `NyaTerm.exe.old` (with_extension would eat `.exe`).
            let backup = match target.file_name().and_then(|name| name.to_str()) {
                Some(name) => target.with_file_name(format!("{name}.old")),
                None => continue,
            };
            let _ = std::fs::remove_file(&backup);
            // A running image cannot be replaced, only renamed: that is the whole
            // trick that lets this process install over itself.
            std::fs::rename(&target, &backup)
                .map_err(|error| format!("挪开 {} 失败：{error}", target.display()))?;
        }
        let mut out = std::fs::File::create(&target)
            .map_err(|error| format!("写 {} 失败：{error}", target.display()))?;
        std::io::copy(&mut entry, &mut out)
            .map_err(|error| format!("解出 {} 失败：{error}", target.display()))?;
    }
    Ok(())
}

/// Relaunch the freshly installed executable and leave the old one to exit.
/// The new process removes the `.old` files this update left behind.
pub fn relaunch(install_dir: &Path) -> Result<(), String> {
    let exe = install_dir.join("NyaTerm.exe");
    if !exe.exists() {
        return Err(format!("{} 不在，更新没有装好", exe.display()));
    }
    std::process::Command::new(&exe)
        .current_dir(install_dir)
        .spawn()
        .map_err(|error| format!("重启新版本失败：{error}"))?;
    Ok(())
}

/// Remove `<name>.old` backups this module left in `install_dir` and its
/// subdirectories. Called once at startup by the relaunched process.
pub fn clean_backups(install_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(install_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            clean_backups(&path);
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) == Some("old") {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn reqwest_client() -> Result<zed_reqwest::blocking::Client, String> {
    zed_reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| format!("建 HTTP 客户端失败：{error}"))
}

fn user_agent() -> String {
    format!("nyaterm-app/{}", env!("CARGO_PKG_VERSION"))
}

/// Parse GitHub's release JSON into the little this module uses.
pub fn parse_release(body: &str) -> Result<ForkRelease, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|error| format!("GitHub 的回答不是 JSON：{error}"))?;
    let tag = value
        .get("tag_name")
        .and_then(|tag| tag.as_str())
        .ok_or_else(|| "release 没有 tag_name".to_string())?;
    let version = tag.trim().trim_start_matches('v').to_string();
    let notes = value
        .get("body")
        .and_then(|body| body.as_str())
        .map(str::trim)
        .filter(|body| !body.is_empty())
        .map(str::to_string);
    let assets = value
        .get("assets")
        .and_then(|assets| assets.as_array())
        .map(|assets| {
            assets
                .iter()
                .filter_map(|asset| {
                    Some(ForkAsset {
                        name: asset.get("name")?.as_str()?.to_string(),
                        download_url: asset.get("browser_download_url")?.as_str()?.to_string(),
                        size: asset.get("size").and_then(|size| size.as_u64()).unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(ForkRelease {
        tag: tag.to_string(),
        version,
        notes,
        assets,
    })
}

/// Whether `candidate` is a newer version than `current`. Both are dot-separated
/// numbers with an optional `-suffix`; a suffix makes a version older than the
/// same numbers without one (`2.1.1-rc1` < `2.1.1`).
pub fn is_newer(candidate: &str, current: &str) -> bool {
    fn split(version: &str) -> (Vec<u64>, bool) {
        let (numbers, pre) = match version.split_once('-') {
            Some((numbers, pre)) => (numbers, !pre.trim().is_empty()),
            None => (version, false),
        };
        (
            numbers
                .split('.')
                .map(|part| part.parse::<u64>().unwrap_or(0))
                .collect(),
            pre,
        )
    }
    let (a, a_pre) = split(candidate.trim());
    let (b, b_pre) = split(current.trim());
    let width = a.len().max(b.len());
    for index in 0..width {
        let left = a.get(index).copied().unwrap_or(0);
        let right = b.get(index).copied().unwrap_or(0);
        if left != right {
            return left > right;
        }
    }
    !a_pre && b_pre
}

/// Where the portable install of this process lives: the folder of the running
/// executable, when that is really a portable install (it carries the layout's
/// marker file). An installed build returns `None`, so this channel never writes
/// into a Program Files install.
pub fn install_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.to_path_buf();
    let layout = nyaterm_core::packaging::portable::windows_portable_layout();
    dir.join(&layout.marker).exists().then_some(dir)
}

/// The release page a person can open when an update cannot be applied in place.
pub fn release_page() -> &'static str {
    RELEASE_PAGE
}

#[cfg(test)]
mod tests {
    use super::{checksum_for, is_newer, parse_release, verify_checksum};

    #[test]
    fn versions_compare_numerically_and_a_suffix_is_older() {
        assert!(is_newer("2.1.1", "2.1.0"));
        assert!(is_newer("2.2.0", "2.1.9"));
        assert!(!is_newer("2.1.0", "2.1.0"));
        assert!(!is_newer("2.0.9", "2.1.0"));
        assert!(!is_newer("v2.1.0-rc1", "2.1.0"));
        assert!(is_newer("2.1.1", "2.1.1-rc1"));
    }

    #[test]
    fn release_json_yields_tag_and_portable_asset() {
        let body = r#"{
          "tag_name": "v2.2.0",
          "body": "  serial bridge  ",
          "assets": [
            {"name": "NyaTerm_2.2.0_windows_x64_portable.zip",
             "browser_download_url": "https://example.invalid/a.zip", "size": 42}
          ]
        }"#;
        let release = parse_release(body).expect("parse");
        assert_eq!(release.version, "2.2.0");
        assert_eq!(release.notes.as_deref(), Some("serial bridge"));
        assert_eq!(release.assets.len(), 1);
        assert_eq!(release.assets[0].size, 42);
    }

    #[test]
    fn checksum_sums_match_only_the_named_file() {
        let sums = "\
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  other.zip
BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB  NyaTerm_2.2.0_windows_x64_portable.zip
not-a-digest  NyaTerm_2.2.0_windows_x64_portable.zip
";
        assert_eq!(
            checksum_for(sums, "NyaTerm_2.2.0_windows_x64_portable.zip").as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert_eq!(checksum_for(sums, "missing.zip"), None);
    }

    #[test]
    fn a_downloaded_archive_must_match_its_digest() {
        let dir = std::env::temp_dir().join(format!("nyaterm-github-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let archive = dir.join("a.zip");
        std::fs::write(&archive, b"portable").expect("write");
        // sha256("portable")
        let digest = "01e782826ae5182220bd6158f883d01ceb1bce659dc020e7c511f802a9aa7737";
        verify_checksum(&archive, digest).expect("matching digest");
        verify_checksum(&archive, &digest.to_ascii_uppercase()).expect("case does not matter");
        assert!(verify_checksum(&archive, &"0".repeat(64)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

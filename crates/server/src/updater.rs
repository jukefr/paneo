use std::cmp::Ordering;
use std::fs::{DirBuilder, File};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use paneo_core::UpdateInfo;
use serde::Deserialize;
use tokio::process::Command;

const DEFAULT_RELEASES_API: &str = "https://api.github.com/repos/jukefr/paneo/releases";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<PreIdent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreIdent {
    Num(u64),
    Str(String),
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (PreIdent::Num(a), PreIdent::Num(b)) => a.cmp(b),
            (PreIdent::Num(_), PreIdent::Str(_)) => Ordering::Less,
            (PreIdent::Str(_), PreIdent::Num(_)) => Ordering::Greater,
            (PreIdent::Str(a), PreIdent::Str(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl SemVer {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let no_prefix = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        // Strip optional build metadata (+...)
        let no_build = no_prefix.split('+').next()?;
        let (core, pre_str) = match no_build.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (no_build, None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts.next()?.parse::<u64>().ok()?;
        let patch = parts.next()?.parse::<u64>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        let pre = match pre_str {
            None => Vec::new(),
            Some(p) => {
                if p.is_empty() {
                    return None;
                }
                let mut idents = Vec::new();
                for ident in p.split('.') {
                    if ident.is_empty() {
                        return None;
                    }
                    if let Ok(n) = ident.parse::<u64>() {
                        idents.push(PreIdent::Num(n));
                    } else {
                        idents.push(PreIdent::Str(ident.to_string()));
                    }
                }
                idents
            }
        };
        Some(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

pub fn current_target_triple() -> Option<&'static str> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    match std::env::consts::ARCH {
        "x86_64" => Some("x86_64-unknown-linux-gnu"),
        "aarch64" => Some("aarch64-unknown-linux-gnu"),
        _ => None,
    }
}

pub fn select_newer_release(
    releases_json: &str,
    current_version: &str,
    target_triple: &str,
) -> Result<Option<UpdateInfo>> {
    let current = SemVer::parse(current_version)
        .with_context(|| format!("invalid current paneo version '{current_version}'"))?;
    let releases: Vec<GitHubRelease> =
        serde_json::from_str(releases_json).context("failed to parse GitHub releases JSON")?;

    let asset_suffix = format!("{target_triple}.tar.gz");
    let mut newer_releases: Vec<(SemVer, GitHubRelease)> = releases
        .into_iter()
        .filter_map(|rel| {
            if rel.draft {
                return None;
            }
            let ver = SemVer::parse(&rel.tag_name)?;
            if ver <= current {
                return None;
            }
            Some((ver, rel))
        })
        .collect();

    // Sort newest-first so we pick the highest release with a matching asset and build a
    // combined changelog across every version newer than the running one.
    newer_releases.sort_by(|a, b| b.0.cmp(&a.0));

    let best_idx = newer_releases.iter().position(|(_, rel)| {
        rel.assets
            .iter()
            .any(|a| a.name.ends_with(&asset_suffix) && !a.browser_download_url.is_empty())
    });
    let Some(idx) = best_idx else {
        return Ok(None);
    };

    let (best_ver, best_rel) = &newer_releases[idx];
    let asset = best_rel
        .assets
        .iter()
        .find(|a| a.name.ends_with(&asset_suffix) && !a.browser_download_url.is_empty())
        .expect("asset checked above");

    let sha256_url = best_rel
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
        .map(|a| a.browser_download_url.clone());

    let latest_version = best_rel
        .tag_name
        .strip_prefix('v')
        .or_else(|| best_rel.tag_name.strip_prefix('V'))
        .unwrap_or(&best_rel.tag_name)
        .to_string();

    // Aggregate changelog bullets across all releases in (current, best_ver] (newest first).
    let included: Vec<&GitHubRelease> = newer_releases
        .iter()
        .filter(|(v, _)| v <= best_ver)
        .map(|(_, r)| r)
        .collect();
    let multi_release = included.len() > 1;
    let mut notes = Vec::new();
    for rel in included {
        let mut items = extract_release_notes(rel.body.as_deref().unwrap_or_default());
        if multi_release {
            items.truncate(2);
            let short_tag = rel.tag_name.trim_start_matches(['v', 'V']);
            for item in items {
                notes.push(format!("[v{short_tag}] {item}"));
            }
        } else {
            notes.extend(items);
        }
        if notes.len() >= 12 {
            notes.truncate(12);
            break;
        }
    }

    Ok(Some(UpdateInfo {
        current_version: current_version.trim_start_matches(['v', 'V']).to_string(),
        latest_version,
        tag: best_rel.tag_name.clone(),
        asset_url: asset.browser_download_url.clone(),
        asset_name: asset.name.clone(),
        sha256_url,
        release_url: best_rel.html_url.clone(),
        notes,
    }))
}

fn extract_release_notes(body: &str) -> Vec<String> {
    let mut bullets = Vec::new();
    let mut fallback = Vec::new();
    let mut in_code_block = false;
    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.starts_with("```") {
            in_code_block = !in_code_block;
            continue;
        }
        if in_code_block
            || line.is_empty()
            || line.starts_with('#')
            || line.starts_with("---")
            || line.starts_with('>')
            || line.starts_with("curl ")
        {
            continue;
        }
        let is_bullet =
            line.starts_with("- ") || line.starts_with("* ") || line.starts_with("• ");
        let stripped = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .or_else(|| line.strip_prefix("• "))
            .unwrap_or(line)
            .trim();
        let cleaned = clean_markdown_inline(stripped);
        if cleaned.is_empty() || cleaned.to_ascii_lowercase().starts_with("full changelog:") {
            continue;
        }
        let concise = first_sentence_if_long(&cleaned, 110);
        if is_bullet {
            bullets.push(concise);
        } else {
            fallback.push(concise);
        }
    }
    let mut out = if !bullets.is_empty() {
        bullets
    } else {
        fallback
    };
    out.truncate(12);
    out
}

fn clean_markdown_inline(input: &str) -> String {
    // Replace markdown links `[label](url)` with `label`.
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open_br) = rest.find('[') {
        out.push_str(&rest[..open_br]);
        let after_br = &rest[open_br + 1..];
        if let Some(mid) = after_br.find("](")
            && let Some(close_par) = after_br[mid + 2..].find(')')
        {
            out.push_str(&after_br[..mid]);
            rest = &after_br[mid + 2 + close_par + 1..];
            continue;
        }
        out.push('[');
        rest = after_br;
    }
    out.push_str(rest);
    out.replace("**", "")
        .replace("__", "")
        .replace('`', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn first_sentence_if_long(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    if let Some(idx) = s.find(". ")
        && s[..idx].chars().count() >= 18
    {
        return s[..idx].to_string();
    }
    s.to_string()
}

pub async fn check_github_releases(current_version: &str) -> Result<Option<UpdateInfo>> {
    let Some(target) = current_target_triple() else {
        return Ok(None);
    };
    let url = std::env::var("PANEO_UPDATE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASES_API.to_string());

    let output = Command::new("curl")
        .args([
            "-fsSL",
            "--connect-timeout",
            "5",
            "--max-time",
            "12",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            &format!("User-Agent: paneo/{current_version}"),
            "--",
            &url,
        ])
        .output()
        .await
        .context("failed to run curl to check GitHub releases")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr.trim();
        if msg.is_empty() {
            bail!("GitHub release check exited with {}", output.status);
        } else {
            bail!("{msg}");
        }
    }

    let body = String::from_utf8(output.stdout).context("GitHub API returned non-UTF-8 response")?;
    select_newer_release(&body, current_version, target)
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn create_private_dir(path: &Path) -> Result<()> {
    DirBuilder::new()
        .mode(0o700)
        .create(path)
        .with_context(|| format!("failed to create private temp dir {}", path.display()))?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    Ok(())
}

pub async fn download_and_install_update(info: &UpdateInfo, target_exe: &Path) -> Result<PathBuf> {
    let target_dir = target_exe
        .parent()
        .context("cannot determine install directory of running paneo binary")?;

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let work_dir = std::env::temp_dir().join(format!("paneo-update-{}-{stamp}", std::process::id()));
    create_private_dir(&work_dir)?;
    let _guard = TempDirGuard(work_dir.clone());

    let asset_name = Path::new(&info.asset_name)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|&n| n == info.asset_name && !n.is_empty() && n != "." && n != "..")
        .with_context(|| format!("invalid release asset name '{}'", info.asset_name))?;
    let tarball_path = work_dir.join(asset_name);
    curl_download(&info.asset_url, &tarball_path).await?;

    if let Some(sums_url) = &info.sha256_url {
        let sums_path = work_dir.join("SHA256SUMS.txt");
        curl_download(sums_url, &sums_path).await?;
        verify_sha256(&tarball_path, &sums_path, &info.asset_name).await?;
    }

    let extract_dir = work_dir.join("extract");
    create_private_dir(&extract_dir)?;
    let tar_out = Command::new("tar")
        .arg("-xzf")
        .arg(&tarball_path)
        .arg("-C")
        .arg(&extract_dir)
        .output()
        .await
        .context("failed to run tar to unpack release archive")?;
    if !tar_out.status.success() {
        let stderr = String::from_utf8_lossy(&tar_out.stderr);
        bail!("failed to extract release archive: {}", stderr.trim());
    }

    let extracted_bin = find_extracted_binary(&extract_dir)
        .context("paneo executable not found inside downloaded release archive")?;
    verify_elf_executable(&extracted_bin)?;
    std::fs::set_permissions(&extracted_bin, std::fs::Permissions::from_mode(0o755))?;

    // Smoke-test the downloaded binary before replacing the installed executable.
    let smoke = Command::new(&extracted_bin)
        .arg("--version")
        .output()
        .await
        .context("failed to verify downloaded paneo executable")?;
    if !smoke.status.success() {
        bail!(
            "downloaded paneo binary failed --version check (status {})",
            smoke.status
        );
    }

    // Atomic replacement via sibling temp file inside the install directory avoids ETXTBSY.
    let staged_path = target_dir.join(format!(".paneo.update.{}.{stamp}", std::process::id()));
    if let Err(e) = std::fs::copy(&extracted_bin, &staged_path) {
        let _ = std::fs::remove_file(&staged_path);
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            bail!(
                "Cannot write to {} (permission denied)",
                target_dir.display()
            );
        }
        return Err(e).with_context(|| {
            format!("failed to stage updated binary in {}", target_dir.display())
        });
    }
    if let Err(e) = std::fs::set_permissions(&staged_path, std::fs::Permissions::from_mode(0o755)) {
        let _ = std::fs::remove_file(&staged_path);
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&staged_path, target_exe) {
        let _ = std::fs::remove_file(&staged_path);
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            bail!(
                "Cannot overwrite {} (permission denied)",
                target_exe.display()
            );
        }
        return Err(e).with_context(|| {
            format!("failed to replace {}", target_exe.display())
        });
    }

    Ok(target_exe.to_path_buf())
}

async fn curl_download(url: &str, dest: &Path) -> Result<()> {
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--connect-timeout",
            "10",
            "--max-time",
            "120",
            "-H",
            &format!("User-Agent: paneo/{}", env!("CARGO_PKG_VERSION")),
            "-o",
        ])
        .arg(dest)
        .arg("--")
        .arg(url)
        .output()
        .await
        .with_context(|| format!("failed to run curl for {url}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = stderr.trim();
        if msg.is_empty() {
            bail!("download failed ({})", out.status);
        } else {
            bail!("download failed: {msg}");
        }
    }
    Ok(())
}

async fn verify_sha256(tarball_path: &Path, sums_path: &Path, asset_name: &str) -> Result<()> {
    let sums_raw = std::fs::read_to_string(sums_path).context("failed to read SHA256SUMS.txt")?;
    let expected = sums_raw.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let digest = parts.next()?;
        let raw_name = parts.next()?;
        let name = raw_name.strip_prefix('*').unwrap_or(raw_name);
        let name = name.strip_prefix("./").unwrap_or(name);
        if name == asset_name {
            Some(digest.to_ascii_lowercase())
        } else {
            None
        }
    });
    let Some(expected_digest) = expected else {
        bail!("SHA256SUMS.txt does not contain checksum for {asset_name}");
    };
    if expected_digest.len() != 64 || !expected_digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("SHA256SUMS.txt contains malformed SHA-256 digest for {asset_name}");
    }

    let out = Command::new("sha256sum")
        .arg("--")
        .arg(tarball_path)
        .output()
        .await
        .context("failed to run sha256sum to verify downloaded archive")?;
    if !out.status.success() {
        bail!("sha256sum failed with status {}", out.status);
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let actual_digest = stdout
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if actual_digest.is_empty() || actual_digest != expected_digest {
        bail!("SHA-256 checksum mismatch for {asset_name}");
    }
    Ok(())
}

fn is_regular_non_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false)
}

fn find_extracted_binary(dir: &Path) -> Option<PathBuf> {
    let direct = dir.join("paneo");
    if is_regular_non_symlink(&direct) {
        return Some(direct);
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if std::fs::symlink_metadata(&path)
            .map(|m| !m.file_type().is_symlink() && m.is_dir())
            .unwrap_or(false)
        {
            let nested = path.join("paneo");
            if is_regular_non_symlink(&nested) {
                return Some(nested);
            }
        }
    }
    None
}

fn verify_elf_executable(path: &Path) -> Result<()> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() || meta.len() < 64 {
        bail!("downloaded paneo binary is incomplete or invalid");
    }
    let mut magic = [0u8; 4];
    let mut f = File::open(path)?;
    f.read_exact(&mut magic)?;
    if &magic != b"\x7fELF" {
        bail!("downloaded paneo file is not a Linux ELF executable");
    }
    Ok(())
}

fn skipped_version_path() -> Option<PathBuf> {
    dirs::state_dir()
        .or_else(dirs::cache_dir)
        .map(|d| d.join("paneo").join("skipped-update"))
}

pub fn load_skipped_version() -> Option<String> {
    let path = skipped_version_path()?;
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn save_skipped_version(tag: &str) -> Result<()> {
    let Some(path) = skipped_version_path() else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, format!("{}\n", tag.trim()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering_handles_alphas_betas_and_stable() {
        let a1 = SemVer::parse("v0.1.0-alpha.1").unwrap();
        let a2 = SemVer::parse("0.1.0-alpha.2").unwrap();
        let a10 = SemVer::parse("v0.1.0-alpha.10").unwrap();
        let b1 = SemVer::parse("v0.1.0-beta.1").unwrap();
        let stable = SemVer::parse("v0.1.0").unwrap();
        let next = SemVer::parse("v0.2.0-alpha.1").unwrap();

        assert!(a1 < a2);
        assert!(a2 < a10);
        assert!(a10 < b1);
        assert!(b1 < stable);
        assert!(stable < next);
        assert_eq!(SemVer::parse("v0.1.0-alpha.2+build.9"), Some(a2));
    }

    #[test]
    fn select_newer_release_picks_highest_matching_asset_and_skips_drafts() {
        let json = r###"[
          {
            "tag_name": "v0.1.0-alpha.9",
            "draft": true,
            "html_url": "https://github.com/jukefr/paneo/releases/tag/v0.1.0-alpha.9",
            "body": "- Draft change",
            "assets": [
              {
                "name": "paneo-v0.1.0-alpha.9-x86_64-unknown-linux-gnu.tar.gz",
                "browser_download_url": "https://example.invalid/draft.tar.gz"
              }
            ]
          },
          {
            "tag_name": "v0.1.0-alpha.1",
            "draft": false,
            "html_url": "https://github.com/jukefr/paneo/releases/tag/v0.1.0-alpha.1",
            "body": "- Initial release",
            "assets": [
              {
                "name": "paneo-v0.1.0-alpha.1-x86_64-unknown-linux-gnu.tar.gz",
                "browser_download_url": "https://example.invalid/a1.tar.gz"
              }
            ]
          },
          {
            "tag_name": "v0.1.0-alpha.2",
            "draft": false,
            "html_url": "https://github.com/jukefr/paneo/releases/tag/v0.1.0-alpha.2",
            "body": "## What's changed\n- **Fix Tab bell** jumping focus\n- Replace single pane on `paneo grab`\n- Add in-app update popup\n",
            "assets": [
              {
                "name": "paneo-v0.1.0-alpha.2-x86_64-unknown-linux-gnu.tar.gz",
                "browser_download_url": "https://example.invalid/a2.tar.gz"
              },
              {
                "name": "SHA256SUMS.txt",
                "browser_download_url": "https://example.invalid/SHA256SUMS.txt"
              }
            ]
          }
        ]"###;

        let found = select_newer_release(json, "0.1.0-alpha.1", "x86_64-unknown-linux-gnu")
            .unwrap()
            .expect("should detect v0.1.0-alpha.2");
        assert_eq!(found.tag, "v0.1.0-alpha.2");
        assert_eq!(found.latest_version, "0.1.0-alpha.2");
        assert_eq!(found.current_version, "0.1.0-alpha.1");
        assert_eq!(found.asset_url, "https://example.invalid/a2.tar.gz");
        assert_eq!(
            found.sha256_url.as_deref(),
            Some("https://example.invalid/SHA256SUMS.txt")
        );
        assert_eq!(
            found.notes,
            vec![
                "Fix Tab bell jumping focus",
                "Replace single pane on paneo grab",
                "Add in-app update popup",
            ]
        );

        // Already on alpha.2 -> returns None.
        let none =
            select_newer_release(json, "0.1.0-alpha.2", "x86_64-unknown-linux-gnu").unwrap();
        assert!(none.is_none());

        // Unsupported arch without matching asset -> returns None.
        let missing_arch =
            select_newer_release(json, "0.1.0-alpha.1", "aarch64-unknown-linux-gnu").unwrap();
        assert!(missing_arch.is_none());
    }

    #[test]
    fn changelog_skips_blockquotes_strips_links_and_aggregates_multi_release_notes() {
        let json = r###"[
          {
            "tag_name": "v0.1.0-alpha.3",
            "draft": false,
            "html_url": "https://github.com/jukefr/paneo/releases/tag/v0.1.0-alpha.3",
            "body": "> [!NOTE]\n> `paneo` is in **alpha**. Expect bugs.\n\n## What's new\n- **Direct keybinds**: added `Alt+Shift+D` ([docs](https://example.invalid/docs))\n- **Rename tabs**: double-click any tab\n",
            "assets": [
              {
                "name": "paneo-v0.1.0-alpha.3-x86_64-unknown-linux-gnu.tar.gz",
                "browser_download_url": "https://example.invalid/a3.tar.gz"
              }
            ]
          },
          {
            "tag_name": "v0.1.0-alpha.2",
            "draft": false,
            "html_url": "https://github.com/jukefr/paneo/releases/tag/v0.1.0-alpha.2",
            "body": "> Alpha notice line\n- Fix Tab bell stealing focus\n",
            "assets": [
              {
                "name": "paneo-v0.1.0-alpha.2-x86_64-unknown-linux-gnu.tar.gz",
                "browser_download_url": "https://example.invalid/a2.tar.gz"
              }
            ]
          }
        ]"###;

        // Jumping from alpha.1 -> alpha.3 aggregates notes from alpha.3 and alpha.2 without blockquotes.
        let found = select_newer_release(json, "0.1.0-alpha.1", "x86_64-unknown-linux-gnu")
            .unwrap()
            .expect("should find v0.1.0-alpha.3");
        assert_eq!(found.tag, "v0.1.0-alpha.3");
        assert_eq!(
            found.notes,
            vec![
                "[v0.1.0-alpha.3] Direct keybinds: added Alt+Shift+D (docs)",
                "[v0.1.0-alpha.3] Rename tabs: double-click any tab",
                "[v0.1.0-alpha.2] Fix Tab bell stealing focus",
            ]
        );
    }

    #[tokio::test]
    async fn download_and_install_verifies_sha256_and_atomically_replaces_binary() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("paneo-upd-e2e-{}-{stamp}", std::process::id()));
        let _guard = TempDirGuard(root.clone());
        let src_dir = root.join("src");
        let dist_dir = root.join("dist");
        let install_dir = root.join("bin");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dist_dir).unwrap();
        std::fs::create_dir_all(&install_dir).unwrap();

        // Use /bin/true (real Linux ELF executable that accepts --version and exits 0) as payload.
        let true_bin = Path::new("/usr/bin/true");
        if !true_bin.is_file() {
            return;
        }
        std::fs::copy(true_bin, src_dir.join("paneo")).unwrap();
        std::fs::set_permissions(src_dir.join("paneo"), std::fs::Permissions::from_mode(0o755))
            .unwrap();

        let asset_name = "paneo-v9.9.9-x86_64-unknown-linux-gnu.tar.gz";
        let tarball = dist_dir.join(asset_name);
        let tar_status = Command::new("tar")
            .arg("-czf")
            .arg(&tarball)
            .arg("-C")
            .arg(&src_dir)
            .arg("paneo")
            .status()
            .await
            .unwrap();
        assert!(tar_status.success());

        // Compute real SHA256SUMS.txt.
        let sum_out = Command::new("sha256sum")
            .arg(&tarball)
            .output()
            .await
            .unwrap();
        assert!(sum_out.status.success());
        let digest = String::from_utf8_lossy(&sum_out.stdout)
            .split_whitespace()
            .next()
            .unwrap()
            .to_string();
        let sums_file = dist_dir.join("SHA256SUMS.txt");
        std::fs::write(&sums_file, format!("{digest}  {asset_name}\n")).unwrap();

        // Pre-populate an old placeholder binary at install_dir/paneo.
        let target_exe = install_dir.join("paneo");
        std::fs::write(&target_exe, b"old-binary-bytes").unwrap();

        let info = UpdateInfo {
            current_version: "0.1.0-alpha.1".into(),
            latest_version: "9.9.9".into(),
            tag: "v9.9.9".into(),
            asset_url: format!("file://{}", tarball.display()),
            asset_name: asset_name.into(),
            sha256_url: Some(format!("file://{}", sums_file.display())),
            release_url: "https://example.invalid/release".into(),
            notes: vec!["Test update".into()],
        };

        let installed = download_and_install_update(&info, &target_exe)
            .await
            .expect("update install should succeed");
        assert_eq!(installed, target_exe);
        let bytes = std::fs::read(&target_exe).unwrap();
        assert_eq!(&bytes[..4], b"\x7fELF");

        // Tampered checksum must fail and leave target_exe intact.
        std::fs::write(
            &sums_file,
            format!("0000000000000000000000000000000000000000000000000000000000000000  {asset_name}\n"),
        )
        .unwrap();
        let err = download_and_install_update(&info, &target_exe)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("checksum mismatch"),
            "unexpected error: {err}"
        );

        // Path-traversal asset names must be rejected before any download/write.
        let bad_info = UpdateInfo {
            asset_name: "../escape.tar.gz".into(),
            ..info
        };
        let bad_err = download_and_install_update(&bad_info, &target_exe)
            .await
            .unwrap_err();
        assert!(
            bad_err.to_string().contains("invalid release asset name"),
            "unexpected error: {bad_err}"
        );

        // Symlinked `paneo` inside archive must be rejected by find_extracted_binary.
        let sym_dir = root.join("sym_test");
        std::fs::create_dir_all(&sym_dir).unwrap();
        std::os::unix::fs::symlink(true_bin, sym_dir.join("paneo")).unwrap();
        assert!(
            find_extracted_binary(&sym_dir).is_none(),
            "find_extracted_binary must reject symlinked binaries"
        );

        // SHA256SUMS.txt with `./` and `*./` prefixes must be accepted.
        let dot_sums = root.join("SHA256SUMS-dot.txt");
        std::fs::write(&dot_sums, format!("{digest}  ./{asset_name}\n")).unwrap();
        verify_sha256(&tarball, &dot_sums, asset_name)
            .await
            .expect("verify_sha256 must accept ./ prefix");
        std::fs::write(&dot_sums, format!("{digest} *./{asset_name}\n")).unwrap();
        verify_sha256(&tarball, &dot_sums, asset_name)
            .await
            .expect("verify_sha256 must accept *./ prefix");

        // Private temp directory must be created with 0o700 permissions.
        let priv_dir = root.join("priv-work");
        create_private_dir(&priv_dir).unwrap();
        let mode = std::fs::metadata(&priv_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn first_sentence_if_long_uses_char_count_not_byte_offset() {
        // 7 CJK chars = 21 bytes (>= 18 bytes) but only 7 chars (< 18 chars), so must NOT cut.
        let short_cjk_prefix = "修复中文渲染问. 第二句非常非常长为了超过四十个字符的限制继续添加更多文字内容在这里";
        assert_eq!(
            first_sentence_if_long(short_cjk_prefix, 20),
            short_cjk_prefix
        );

        // 18 CJK chars before ". " -> should cut cleanly at the first sentence.
        let long_cjk_prefix = "一二三四五六七八九十一二三四五六七八. 第二句非常非常长超过了最大限制所以这里被截断";
        assert_eq!(
            first_sentence_if_long(long_cjk_prefix, 25),
            "一二三四五六七八九十一二三四五六七八"
        );
    }
}

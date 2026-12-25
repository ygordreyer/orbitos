#[cfg(any(feature = "miyoo", test))]
use crate::network_cache::ExclusiveFile;
use anyhow::{Context, Result};
use common::constants::{ALLIUM_SD_ROOT, ALLIUM_UPDATE_SETTINGS};
use common::{
    battery::Battery,
    platform::{DefaultPlatform, Platform},
};
use const_hex::ToHexExt;
use log::{debug, info, warn};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};
use std::time::Instant;
use tokio::sync::mpsc;
use tokio::sync::mpsc::UnboundedSender;

const GITHUB_REPOSITORY: &str = "ygordreyer/orbitos";
const RELEASE_FILE: &str = "orbitos-update.zip";
const USER_AGENT: &str = "OrbitOS-Updater";

static UPDATE_FILE_PATH: LazyLock<PathBuf> =
    LazyLock::new(|| ALLIUM_SD_ROOT.join(".orbitos-update/download.zip"));

/// The device has no system certificate store, so the Mozilla root set is compiled in instead of
/// going through reqwest's platform verifier.
static TLS_CONFIG: LazyLock<rustls::ClientConfig> = LazyLock::new(|| {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("ring supports the default protocol versions")
    .with_root_certificates(roots)
    .with_no_client_auth();

    // A preconfigured config bypasses reqwest's own ALPN setup, and http2 is not compiled in.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
});

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .tls_backend_preconfigured(TLS_CONFIG.clone())
        .https_only(true)
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(30))
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .context("Failed to build HTTP client")
}

/// Update channel selection
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum UpdateChannel {
    #[default]
    Stable,
    Beta,
}

/// Update settings that are persisted to disk
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UpdateSettings {
    pub channel: UpdateChannel,
}

impl UpdateSettings {
    pub fn load() -> Result<Self> {
        if ALLIUM_UPDATE_SETTINGS.exists() {
            debug!("found update settings, loading from file");
            let file = File::open(ALLIUM_UPDATE_SETTINGS.as_path())?;
            if let Ok(json) = serde_json::from_reader(file) {
                return Ok(json);
            }
            warn!("failed to read update settings file, removing");
            fs::remove_file(ALLIUM_UPDATE_SETTINGS.as_path())?;
        }
        Ok(Self::default())
    }

    pub fn save(&self) -> Result<()> {
        fs::create_dir_all(ALLIUM_UPDATE_SETTINGS.parent().unwrap())?;
        let file = File::create(ALLIUM_UPDATE_SETTINGS.as_path())?;
        serde_json::to_writer(file, &self)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct GitHubRelease {
    pub tag_name: String,
    pub assets: Vec<GitHubAsset>,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub body: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GitHubAsset {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub digest: Option<String>,
    #[serde(default)]
    pub size: u64,
}

/// Download progress information
#[derive(Debug, Clone)]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: u64,
}

impl DownloadProgress {
    pub fn percentage(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            self.downloaded as f32 / self.total as f32 * 100.0
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Emulator {
    pub core: String,
    pub name: String,
    pub version: String,
    pub sha256: String,
    pub asset: String,
    #[serde(default = "compatible")]
    pub states_compatible: bool,
    pub state_dirs: Vec<String>,
    pub license: String,
    pub source_url: String,
    pub notes: String,
}

fn compatible() -> bool {
    true
}

impl Emulator {
    pub(crate) fn configure(&self, cmd: &mut Command) {
        cmd.env("CORE_SHA", &self.sha256)
            .env("STATE_DIRS", self.state_dirs.join("\n"))
            .env("STATES_COMPATIBLE", if self.states_compatible { "1" } else { "0" });
    }
}

#[derive(Clone, Debug)]
pub struct Offer {
    pub name: String,
    pub installed: String,
    pub current: bool,
    pub version: String,
    pub notes: String,
    pub asset: GitHubAsset,
    pub emulator: Option<Emulator>,
}

impl Offer {
    pub fn id(&self) -> &str {
        self.emulator.as_ref().map_or("orbitos", |e| &e.core)
    }
}

#[derive(Debug, Default)]
pub struct Catalog {
    pub os: Option<Box<Offer>>,
    pub cores: Vec<Offer>,
    pub catalog_error: bool,
}

pub enum Event {
    Progress(DownloadProgress),
    Installing,
    Checked(Catalog),
    Restarting,
    Error(String),
}

fn version(s: &str) -> Option<Version> {
    Version::parse(s.trim().trim_start_matches('v')).ok()
}

pub fn installed() -> String {
    fs::read_to_string(ALLIUM_SD_ROOT.join(".allium/version.txt"))
        .ok()
        .filter(|s| version(s).is_some())
        .map(|s| s.trim().to_owned())
        // Development builds have no release number; offer them every release.
        .unwrap_or_else(|| "0.0.0".to_owned())
}

pub fn emulator_history() -> Vec<(String, String)> {
    let mut result = Vec::new();
    if let Ok(entries) = fs::read_dir(ALLIUM_SD_ROOT.join(".orbitos-update")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.eq_ignore_ascii_case("orbitos")
                && let Some(v) = previous(&name)
            {
                result.push((name, v));
            }
        }
    }
    result.sort();
    result
}

pub fn undone() -> Option<String> {
    let notice = fs::read_to_string(ALLIUM_SD_ROOT.join(".orbitos-update/undone")).ok()?;
    let mut fields = notice.split_whitespace();
    Some(format!(
        "{} {} to {}",
        fields.next()?,
        fields.next()?,
        fields.next()?
    ))
}

pub fn previous(name: &str) -> Option<String> {
    let dir = ALLIUM_SD_ROOT
        .join(".orbitos-update")
        .join(name)
        .join("journal");
    if !dir.join("confirmed").is_dir() {
        return None;
    }
    Some(
        fs::read_to_string(dir.join("previous"))
            .ok()?
            .trim()
            .to_owned(),
    )
}

fn newest<'a>(
    releases: &'a [GitHubRelease],
    current: &str,
    channel: UpdateChannel,
) -> Option<&'a GitHubRelease> {
    let current = version(current)?;
    releases
        .iter()
        .filter_map(|r| {
            let candidate = version(&r.tag_name)?;
            if r.draft
                || (channel == UpdateChannel::Stable && (r.prerelease || !candidate.pre.is_empty()))
                || !candidate.cmp_precedence(&current).is_gt()
            {
                return None;
            }
            Some((candidate, r))
        })
        .max_by(|a, b| a.0.cmp_precedence(&b.0))
        .map(|(_, r)| r)
}

fn asset<'a>(release: &'a GitHubRelease, name: &str) -> Result<&'a GitHubAsset> {
    release
        .assets
        .iter()
        .find(|a| a.name == name)
        .context("Missing release file")
}

async fn releases(path: &str) -> Result<reqwest::Response> {
    let url = format!("https://api.github.com/repos/{GITHUB_REPOSITORY}/releases{path}");
    client()?
        .get(url)
        .send()
        .await
        .context("Check Wi-Fi and try again")?
        .error_for_status()
        .context("Release service unavailable")
}

fn verify(hash: &str, digest: &str, downloaded: u64, size: u64) -> Result<()> {
    anyhow::ensure!(downloaded == size && size > 0, "Incomplete download");
    anyhow::ensure!(
        digest.strip_prefix("sha256:") == Some(hash),
        "Damaged download"
    );
    Ok(())
}

fn core_offer(mut entry: Emulator, release: &GitHubRelease) -> Result<Option<Offer>> {
    for dir in &mut entry.state_dirs {
        if !dir.contains('/') && !dir.is_empty() {
            *dir = format!("Saves/CurrentProfile/states/{dir}");
        }
    }
    anyhow::ensure!(
        !entry.core.is_empty()
            && entry
                .core
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
            && !entry.core.eq_ignore_ascii_case("orbitos")
            // Without a list the installer would set aside every emulator's states.
            && (entry.states_compatible || !entry.state_dirs.is_empty())
            && entry
                .state_dirs
                .iter()
                .all(|dir| dir.starts_with("Saves/CurrentProfile/states/")
                    && !dir.contains(['\r', '\n'])
                    && !dir.contains("..")),
        "Invalid emulator entry"
    );
    let path = ALLIUM_SD_ROOT
        .join("RetroArch/.retroarch/cores")
        .join(format!("{}_libretro.so", entry.core));
    if !path.is_file() {
        return Ok(None);
    }
    let mut hash = Sha256::new();
    let mut file = File::open(path)?;
    let mut buffer = [0u8; 32 * 1024];
    loop {
        let len = file.read(&mut buffer)?;
        if len == 0 {
            break;
        }
        hash.update(&buffer[..len]);
    }
    let digest: String = hash.finalize().encode_hex();
    let current = digest == entry.sha256;
    anyhow::ensure!(
        entry.sha256.len() == 64 && entry.sha256.bytes().all(|c| c.is_ascii_hexdigit()),
        "Invalid core checksum"
    );
    let journal = ALLIUM_SD_ROOT
        .join(".orbitos-update")
        .join(&entry.core)
        .join("journal");
    let installed = if current {
        entry.version.clone()
    } else {
        fs::read_to_string(journal.join("version"))
            .map(|v| v.trim().to_owned())
            .unwrap_or_else(|_| format!("#{}", &digest[..8]))
    };
    Ok(Some(Offer {
        name: entry.name.clone(),
        installed,
        current,
        version: entry.version.clone(),
        notes: entry.notes.clone(),
        asset: asset(release, &entry.asset)?.clone(),
        emulator: Some(entry),
    }))
}

async fn emulators() -> Result<Vec<Offer>> {
    let release: GitHubRelease = releases("/tags/emulators").await?.json().await?;
    let index = asset(&release, "emulators.json")?;
    anyhow::ensure!(index.size <= 1024 * 1024, "Emulator list too large");
    let bytes = client()?
        .get(&index.browser_download_url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    verify(
        &Sha256::digest(&bytes).encode_hex(),
        index.digest.as_deref().unwrap_or_default(),
        bytes.len() as u64,
        index.size,
    )?;
    let entries: Vec<Emulator> = serde_json::from_slice(&bytes)?;
    let mut seen = std::collections::HashSet::new();
    anyhow::ensure!(
        entries
            .iter()
            .all(|entry| seen.insert(entry.core.to_ascii_lowercase())),
        "Duplicate emulator identifier"
    );
    tokio::task::spawn_blocking(move || {
        entries
            .into_iter()
            .filter_map(|entry| core_offer(entry, &release).transpose())
            .collect()
    })
    .await?
}

pub async fn check(channel: UpdateChannel, current: String) -> Result<Catalog> {
    let list: Vec<GitHubRelease> = releases("?per_page=100")
        .await?
        .json()
        .await
        .context("Invalid release list")?;
    let os = if let Some(release) = newest(&list, &current, channel) {
        Some(Box::new(Offer {
            name: common::product::NAME.to_owned(),
            installed: current,
            current: false,
            version: release.tag_name.clone(),
            notes: release.body.clone().unwrap_or_default(),
            asset: asset(release, RELEASE_FILE)?.clone(),
            emulator: None,
        }))
    } else {
        None
    };
    let cores = emulators().await;
    if let Err(error) = &cores {
        warn!("Emulator catalog: {error:#}");
    }
    Ok(Catalog {
        os,
        catalog_error: cores.is_err(),
        cores: cores.unwrap_or_default(),
    })
}

fn preflight(percent: i32, charging: bool, size: u64, available: u64) -> Result<()> {
    anyhow::ensure!(charging || percent >= 30, "Charge battery to 30%");
    anyhow::ensure!(
        available >= size.saturating_mul(3).saturating_add(100 * 1024 * 1024),
        "Not enough free space"
    );
    Ok(())
}

fn power() -> Result<(i32, bool)> {
    DefaultPlatform::new()?
        .battery()?
        .sample()?
        .context("Cannot read battery")
}

fn check_card(size: u64) -> Result<()> {
    let (percent, charging) = power()?;
    let work = UPDATE_FILE_PATH.parent().unwrap();
    anyhow::ensure!(!work.is_symlink(), "Invalid update directory");
    if UPDATE_FILE_PATH.exists() {
        fs::remove_file(&*UPDATE_FILE_PATH)?;
    }
    let output = Command::new("df")
        .arg("-Pk")
        .arg(&*ALLIUM_SD_ROOT)
        .output()?;
    let free = String::from_utf8_lossy(&output.stdout)
        .lines()
        .last()
        .and_then(|s| s.split_whitespace().nth(3))
        .and_then(|s| s.parse::<u64>().ok())
        .context("Cannot read card space")?;
    preflight(percent, charging, size, free.saturating_mul(1024))?;
    fs::create_dir_all(work)?;
    Ok(())
}

fn installer() -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg(ALLIUM_SD_ROOT.join(".allium/scripts/orbitos-update.sh"))
        .env("ROOT", &*ALLIUM_SD_ROOT);
    cmd
}

fn change(offer: Option<&Offer>, name: &str, installed: &str) -> Result<()> {
    let (percent, charging) = power()?;
    preflight(percent, charging, 0, u64::MAX)?;
    let mut cmd = installer();
    cmd.env("BATTERY", percent.to_string())
        .env("CHARGING", if charging { "1" } else { "0" });
    if let Some(offer) = offer {
        let kind = if let Some(core) = &offer.emulator {
            core.configure(&mut cmd);
            "emulator"
        } else {
            "os"
        };
        cmd.arg("apply")
            .arg(&*UPDATE_FILE_PATH)
            .env("INSTALLED_VERSION", installed)
            .env(
                "EXPECTED",
                format!("{kind}:{name}:{}", offer.version.trim_start_matches('v')),
            );
    } else {
        cmd.args(["goback", name]);
    }
    let result = cmd.output().context("Cannot start installer")?;
    if !result.status.success() {
        let err = String::from_utf8_lossy(&result.stderr);
        anyhow::bail!("{}", err.lines().last().unwrap_or("Install failed"));
    }
    Ok(())
}

pub async fn install(offer: Offer, tx: &UnboundedSender<Event>) -> Result<()> {
    #[cfg(feature = "miyoo")]
    let awake = ExclusiveFile::stay_awake("/tmp/stay_awake".as_ref(), &ALLIUM_SD_ROOT)?;
    let size = offer.asset.size;
    tokio::task::spawn_blocking(move || {
        confirm_before_exec()?;
        check_card(size)
    }).await??;
    let result = download_update_with_progress(&offer.asset, tx).await;
    if result.is_ok() {
        let _ = tx.send(Event::Installing);
    }
    tokio::task::spawn_blocking(move || {
        #[cfg(feature = "miyoo")]
        let _awake = awake;
        let applied = result.and_then(|_| change(Some(&offer), offer.id(), &offer.installed));
        let _ = fs::remove_file(&*UPDATE_FILE_PATH);
        applied
    })
    .await??;
    Ok(())
}

pub async fn go_back(name: String) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        #[cfg(feature = "miyoo")]
        let _awake = ExclusiveFile::stay_awake("/tmp/stay_awake".as_ref(), &ALLIUM_SD_ROOT)?;
        confirm_before_exec()?;
        change(None, &name, "")
    })
    .await??;
    Ok(())
}

#[cfg(any(feature = "miyoo", test))]
const CONFIRM_SECONDS: u64 = 30;

fn confirm_pending(base: &std::path::Path, cmd: &mut Command) -> Result<()> {
    let Ok(entries) = fs::read_dir(base) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let journal = entry.path().join("journal");
        if journal.join("tried").is_dir()
            && !journal.join("confirmed").is_dir()
            && !journal.join("restoring").is_dir()
        {
            let result = cmd.arg("confirm").output().context("Cannot start update confirmation")?;
            if !result.status.success() {
                let err = String::from_utf8_lossy(&result.stderr);
                anyhow::bail!("{}", err.lines().last().unwrap_or("Update confirmation failed"));
            }
            break;
        }
    }
    Ok(())
}

pub fn confirm_before_exec() -> Result<()> {
    confirm_pending(UPDATE_FILE_PATH.parent().unwrap(), &mut installer())
        .inspect_err(|error| warn!("Update confirmation failed: {error:#}"))
}

#[cfg(feature = "miyoo")]
pub fn confirm_after_healthy_start() {
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(CONFIRM_SECONDS)).await;
        let _ = tokio::task::spawn_blocking(confirm_before_exec).await;
    });
}

#[cfg(feature = "miyoo")]
pub fn restart() -> Result<()> {
    // Run from memory so the card can be remounted read-only.
    let script = "/tmp/clean-shutdown.sh";
    fs::write(
        script,
        include_str!("../../common/src/platform/miyoo/clean-shutdown.sh"),
    )?;
    use std::os::unix::process::CommandExt;
    Err(Command::new("/bin/sh")
        .args([script, "reboot"])
        .exec()
        .into())
}

#[cfg(not(feature = "miyoo"))]
pub fn restart() -> Result<()> {
    anyhow::bail!("Restart to finish update")
}

enum StorageMessage {
    Chunk(Vec<u8>),
    Finish,
}

// A bounded queue limits SD-card backpressure to two chunks. The worker also owns
// the writer's drop, so cancellation cannot flush a BufWriter on the UI thread.
fn spawn_storage_writer<W, F>(
    create: F,
) -> (
    mpsc::Sender<StorageMessage>,
    tokio::task::JoinHandle<Result<String>>,
)
where
    W: Write + Send + 'static,
    F: FnOnce() -> std::io::Result<W> + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel(2);
    let task = tokio::task::spawn_blocking(move || {
        let mut writer = create().context("Failed to create update file")?;
        let mut hasher = Sha256::new();
        while let Some(message) = rx.blocking_recv() {
            match message {
                StorageMessage::Chunk(chunk) => {
                    writer
                        .write_all(&chunk)
                        .context("Failed to write to file")?;
                    hasher.update(&chunk);
                }
                StorageMessage::Finish => {
                    writer.flush().context("Failed to flush file")?;
                    return Ok(hasher.finalize().encode_hex());
                }
            }
        }
        anyhow::bail!("Update download cancelled before completion")
    });
    (tx, task)
}

async fn download_update_with_progress(
    asset: &GitHubAsset,
    event_tx: &UnboundedSender<Event>,
) -> Result<()> {
    let expected_hash = asset
        .digest
        .as_ref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .context("Missing release checksum")?;
    anyhow::ensure!(expected_hash.len() == 64, "Invalid release checksum");

    info!("Downloading from: {}", asset.browser_download_url);
    let mut response = client()?
        .get(&asset.browser_download_url)
        .send()
        .await
        .context("Check Wi-Fi and try again")?;

    if !response.status().is_success() {
        anyhow::bail!("Failed to download update: HTTP {}", response.status());
    }

    // Get content length for progress reporting
    let total_size = asset.size;
    if let Some(size) = response.content_length() {
        anyhow::ensure!(size == total_size, "Incomplete download");
    }
    let mut downloaded: u64 = 0;

    // Create file and hasher
    info!("Writing update to {}", UPDATE_FILE_PATH.display());
    let (storage_tx, storage_task) =
        spawn_storage_writer(|| File::create_new(&*UPDATE_FILE_PATH).map(BufWriter::new));

    // Join the writer even on a failed read. The next attempt must never race
    // a delayed create or flush from an earlier download.
    let transfer = async {
        let mut last_progress = Instant::now();
        while let Some(chunk) = response.chunk().await.context("Download interrupted")? {
            downloaded += chunk.len() as u64;
            anyhow::ensure!(downloaded <= total_size, "Incorrect download size");
            storage_tx
                .send(StorageMessage::Chunk(chunk.to_vec()))
                .await
                .map_err(|_| anyhow::anyhow!("Card write failed"))?;
            if last_progress.elapsed().as_secs() >= 1 || downloaded == total_size {
                last_progress = Instant::now();
                let _ = event_tx.send(Event::Progress(DownloadProgress {
                    downloaded,
                    total: total_size,
                }));
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;
    let _ = storage_tx.send(StorageMessage::Finish).await;
    let calculated_hash = storage_task
        .await
        .context("Update storage worker failed")??;
    transfer?;

    info!("Verifying SHA256 checksum...");

    verify(
        &calculated_hash,
        asset.digest.as_deref().unwrap_or_default(),
        downloaded,
        total_size,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn slow_download_storage_keeps_runtime_timers_responsive() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use std::time::Duration;

        struct SlowWriter {
            entered: mpsc::UnboundedSender<usize>,
            release: std::sync::mpsc::Receiver<()>,
            completed: Arc<AtomicUsize>,
            bytes: Arc<std::sync::Mutex<Vec<u8>>>,
        }
        impl Write for SlowWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.entered.send(1).unwrap();
                self.release.recv_timeout(Duration::from_secs(2)).unwrap();
                self.bytes.lock().unwrap().extend_from_slice(bytes);
                self.completed.store(2, Ordering::SeqCst);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.entered.send(2).unwrap();
                self.release.recv_timeout(Duration::from_secs(2)).unwrap();
                self.completed.store(3, Ordering::SeqCst);
                Ok(())
            }
        }

        let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let completed = Arc::new(AtomicUsize::new(0));
        let worker_completed = Arc::clone(&completed);
        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let worker_bytes = Arc::clone(&bytes);
        let (storage, task) = spawn_storage_writer(move || {
            entered_tx.send(0).unwrap();
            release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            worker_completed.store(1, Ordering::SeqCst);
            Ok(SlowWriter {
                entered: entered_tx,
                release: release_rx,
                completed: worker_completed,
                bytes: worker_bytes,
            })
        });
        storage
            .send(StorageMessage::Chunk(b"update bytes".to_vec()))
            .await
            .unwrap();
        storage.send(StorageMessage::Finish).await.unwrap();
        for stage in 0..3 {
            assert_eq!(entered_rx.recv().await, Some(stage));
            tokio::time::sleep(Duration::from_millis(20)).await;
            // The timer ran while create, write or flush was still blocked.
            assert_eq!(completed.load(Ordering::SeqCst), stage);
            release_tx.send(()).unwrap();
        }
        let hash = task.await.unwrap().unwrap();
        assert_eq!(*bytes.lock().unwrap(), b"update bytes");
        assert_eq!(hash, Sha256::digest(b"update bytes").encode_hex());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn download_storage_propagates_create_write_and_flush_errors() {
        struct FailingWriter(bool);
        impl Write for FailingWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.0 {
                    Err(std::io::Error::other("write error"))
                } else {
                    Ok(bytes.len())
                }
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("flush error"))
            }
        }
        for failure in ["create", "write", "flush"] {
            let (storage, task) = spawn_storage_writer(move || {
                if failure == "create" {
                    Err(std::io::Error::other("create error"))
                } else {
                    Ok(FailingWriter(failure == "write"))
                }
            });
            let _ = storage.send(StorageMessage::Chunk(vec![1])).await;
            let _ = storage.send(StorageMessage::Finish).await;
            let error = task.await.unwrap().unwrap_err();
            assert!(
                format!("{error:#}").contains(&format!("{failure} error")),
                "{error:#}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_download_storage_drops_writer_on_worker() {
        struct DropWriter {
            dropped: Option<tokio::sync::oneshot::Sender<bool>>,
            ui_thread: std::thread::ThreadId,
        }
        impl Write for DropWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl Drop for DropWriter {
            fn drop(&mut self) {
                let _ = self
                    .dropped
                    .take()
                    .unwrap()
                    .send(std::thread::current().id() != self.ui_thread);
            }
        }
        let ui_thread = std::thread::current().id();
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let (storage, task) = spawn_storage_writer(move || {
            Ok(DropWriter {
                dropped: Some(dropped_tx),
                ui_thread,
            })
        });
        drop(storage);
        assert!(task.await.unwrap().is_err());
        assert!(dropped_rx.await.unwrap());
    }
}
#[cfg(test)]
mod offline_tests {
    use super::*;

    #[test]
    fn update_entry_points_on_temporary_card() {
        if std::env::var_os("OTA_TEST_CARD").is_none() {
            let root = std::env::temp_dir().join(format!("ota-entry-{}", std::process::id()));
            fs::create_dir_all(&root).unwrap();
            let result = Command::new(std::env::current_exe().unwrap())
                .arg("update_entry_points_on_temporary_card")
                .env("ALLIUM_SD_ROOT", &root)
                .env("OTA_TEST_CARD", &root)
                .env("PATH", root.join("tools"))
                .status().unwrap();
            fs::remove_dir_all(root).unwrap();
            assert!(result.success());
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let root = PathBuf::from(std::env::var_os("OTA_TEST_CARD").unwrap());
        assert_eq!(*ALLIUM_SD_ROOT, root);
        let df = root.join("tools/df");
        fs::create_dir_all(df.parent().unwrap()).unwrap();
        fs::write(&df, "#!/bin/sh\n[ -e \"$ALLIUM_SD_ROOT/.orbitos-update/download.zip\" ] && exit 1\necho card 200000 0 200000\n").unwrap();
        fs::set_permissions(&df, fs::Permissions::from_mode(0o755)).unwrap();
        let base = UPDATE_FILE_PATH.parent().unwrap();
        fs::create_dir_all(base).unwrap();
        fs::write(&*UPDATE_FILE_PATH, "partial").unwrap();
        let space = check_card(1024);
        let script = root.join(".allium/scripts/orbitos-update.sh");
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        fs::write(script, "echo \"$1\" >> \"$ROOT/calls\"\nexit 1\n").unwrap();
        fs::create_dir_all(base.join("demo/journal/tried")).unwrap();
        let offer = Offer {
            name: "OS".into(), installed: "1".into(), version: "2".into(), current: false,
            notes: String::new(), emulator: None,
            asset: GitHubAsset { name: String::new(), browser_download_url: String::new(), digest: None, size: 1 },
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let install_error = runtime.block_on(install(offer, &tx)).unwrap_err();
        let back_error = runtime.block_on(go_back("orbitos".into())).unwrap_err();
        assert_eq!(fs::read_to_string(root.join("calls")).unwrap(), "confirm\nconfirm\n");
        for error in [install_error, back_error] {
            assert!(error.to_string().contains("confirmation failed"), "{error}");
        }
        assert!(space.is_ok(), "{space:?}");
    }

    #[test]
    fn confirm_only_tried_updates_before_exec() {
        assert_eq!(CONFIRM_SECONDS, 30);
        let base = std::env::temp_dir().join(format!("ota-confirm-{}", std::process::id()));
        let journal = base.join("demo/journal");
        fs::create_dir_all(journal.join("pending")).unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "echo confirmed >> calls; exit 1"])
            .current_dir(&base);
        confirm_pending(&base, &mut cmd).unwrap();
        assert!(!base.join("calls").exists());
        fs::create_dir(journal.join("tried")).unwrap();
        confirm_pending(&base, &mut cmd).unwrap_err();
        fs::create_dir(journal.join("confirmed")).unwrap();
        confirm_pending(&base, &mut cmd).unwrap();
        assert_eq!(fs::read_to_string(base.join("calls")).unwrap(), "confirmed\n");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn awake_guard_respects_an_existing_owner() {
        let path = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("ota-awake-{}", std::process::id()));
        {
            let _guard = ExclusiveFile::stay_awake(&path, path.parent().unwrap()).unwrap();
            assert!(path.is_file());
        }
        assert!(!path.exists());
        fs::write(&path, "owner").unwrap();
        drop(ExclusiveFile::stay_awake(&path, path.parent().unwrap()).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "owner");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn release_order_and_channels() {
        let releases: Vec<GitHubRelease> = serde_json::from_str(
            r#"[
            {"tag_name":"v1.9.0","assets":[]},
            {"tag_name":"v1.10.0-beta.2","prerelease":true,"assets":[]},
            {"tag_name":"v1.10.0-beta.10","prerelease":true,"assets":[]},
            {"tag_name":"emulators","assets":[]}
        ]"#,
        )
        .unwrap();
        assert!(newest(&releases, "1.9.0", UpdateChannel::Stable).is_none());
        assert!(newest(&releases, "1.11.0", UpdateChannel::Beta).is_none());
        assert_eq!(
            newest(&releases, "1.9.0", UpdateChannel::Beta)
                .unwrap()
                .tag_name,
            "v1.10.0-beta.10"
        );
        assert_eq!(
            newest(&releases, "1.8.0", UpdateChannel::Stable)
                .unwrap()
                .tag_name,
            "v1.9.0"
        );
    }

    #[test]
    fn offline_integrity_and_limits() {
        assert!(verify("deadbeef", "sha256:abc", 5, 5).is_err());
        assert!(verify("abc", "sha256:abc", 4, 5).is_err());
        assert!(preflight(29, false, 100, u64::MAX).is_err());
        assert!(preflight(30, false, 100, 100 * 1024 * 1024 + 299).is_err());
        assert!(preflight(1, true, 100, 100 * 1024 * 1024 + 300).is_ok());
    }
}

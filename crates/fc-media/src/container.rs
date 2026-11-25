//! yt-dlp and ffmpeg in containers, one isolated network and gateway per extraction.
//!
//! ```text
//!   yt-dlp ──proxy──▶ gateway (fc-egress, host allowlist) ──policy-checked──▶ the internet
//!     │ (--internal network: no other route, no DNS)
//!   /work (volume) ──▶ ffmpeg (no network; local files only) ──▶ ferrocrawl
//! ```
//!
//! A gateway per extraction makes every refusal in its log attributable to that extraction, and
//! means nothing is shared between principals.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use fc_core::config::Config;
use fc_core::hosts::host_allowed;
use fc_core::{ErrorCode, FcError, FcResult};
use fc_net::own::{deny_argument, own_public_networks};
use ipnet::IpNet;
use serde_json::{Value, json};
use tempfile::{NamedTempFile, TempPath};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::runtime::{self, Finished};
use crate::{MediaExtractor, MediaFile, MediaInfo, MediaOutput, MediaRequest, media_unavailable};

const PROXY_PORT: u16 = 3128;
const READY_TIMEOUT: Duration = Duration::from_secs(15);
const REFUSED: &str = "egress proxy refused a request";
const NAME_PREFIX: &str = "ferrocrawl-media-";
/// What one extraction creates: containers, then its network and volume.
const PARTS: [&str; 7] = ["dl", "ls", "ff", "cp", "gw", "net", "work"];
/// How long after its deadline an extraction may still be removing what it created.
const REMOVAL_GRACE: Duration = Duration::from_secs(300);
/// Demuxers ffmpeg may use. Playlist and device formats (hls, concat, dash, lavfi, ...) are out:
/// they would let a downloaded file name other inputs.
const DEMUXERS: &str = "aac,ac3,aiff,asf,avi,eac3,flac,flv,m4v,matroska,webm,\
mov,mp4,m4a,3gp,3g2,mj2,mp3,mpeg,mpegts,mpegvideo,h264,hevc,ogg,opus,wav,w64";

/// Everything needed to run extractions.
#[derive(Debug, Clone)]
pub struct MediaSettings {
    pub egress_image: String,
    pub media_image: String,
    pub yt_dlp: String,
    pub ffmpeg: String,
    pub allowed_hosts: Vec<String>,
    pub allowed_ports: Vec<u16>,
    /// CIDRs exempt from the private-network block (the operator's `target_allowlist_cidrs`).
    pub allow_cidrs: Vec<String>,
    pub block_private_networks: bool,
    pub max_bytes: u64,
    pub max_duration: Duration,
    pub queue: Duration,
    /// Labels every container, network and volume (`ferrocrawl.instance`), as the browser's.
    pub instance: String,
    /// Extra `/etc/hosts` entries for the gateway (tests model DNS answers with these).
    pub gateway_hosts: Vec<(String, String)>,
}

impl MediaSettings {
    /// Settings from the operator's configuration.
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self {
            egress_image: config.security.egress_image.clone(),
            media_image: config.media.image.clone(),
            yt_dlp: config.media.yt_dlp.clone(),
            ffmpeg: config.media.ffmpeg.clone(),
            allowed_hosts: config.media.allowed_hosts.clone(),
            allowed_ports: config.fetch.allowed_ports.clone(),
            allow_cidrs: config.security.target_allowlist_cidrs.clone(),
            block_private_networks: config.security.block_private_networks,
            max_bytes: config.media.max_bytes,
            max_duration: Duration::from_secs(config.media.max_duration_secs),
            queue: Duration::from_millis(config.fetch.timeouts_ms.queue),
            instance: format!("{:08x}", rand::random::<u32>()),
            gateway_hosts: Vec::new(),
        }
    }
}

/// How the container CLI is found.
#[derive(Debug, Clone)]
enum Runtime {
    /// `security.sandbox`, looked up for every extraction.
    Detect(String),
    Fixed(String),
}

/// Extracts media inside containers (see the module documentation).
#[derive(Debug)]
pub struct ContainerMedia {
    settings: MediaSettings,
    runtime: Runtime,
    permits: Arc<Semaphore>,
    max_concurrent: usize,
}

impl ContainerMedia {
    /// Build from configuration. The runtime is only looked for when an extraction runs.
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self {
            settings: MediaSettings::from_config(config),
            runtime: Runtime::Detect(config.security.sandbox.clone()),
            permits: Arc::new(Semaphore::new(config.media.max_concurrent.max(1))),
            max_concurrent: config.media.max_concurrent.max(1),
        }
    }

    /// Use a specific container CLI and settings (tests).
    #[must_use]
    pub fn with_runtime(runtime: &str, settings: MediaSettings, max_concurrent: usize) -> Self {
        Self {
            settings,
            runtime: Runtime::Fixed(runtime.to_owned()),
            permits: Arc::new(Semaphore::new(max_concurrent.max(1))),
            max_concurrent: max_concurrent.max(1),
        }
    }

    async fn runtime(&self) -> Result<String, String> {
        match &self.runtime {
            Runtime::Fixed(bin) => Ok(bin.clone()),
            Runtime::Detect(sandbox) => match runtime::detect(sandbox).await {
                Some(bin) => Ok(bin),
                None => Err(match sandbox.as_str() {
                    "none" => {
                        "`security.sandbox = \"none\"` disables the isolation boundary".into()
                    }
                    "nsjail" | "bwrap" => format!(
                        "the `{sandbox}` isolation back end is not built; use `docker` or `podman`"
                    ),
                    _ => "no container runtime is installed and running".into(),
                }),
            },
        }
    }

    async fn check_images(&self, bin: &str) -> Result<(), String> {
        for image in [&self.settings.egress_image, &self.settings.media_image] {
            runtime::cli(bin, &["image", "inspect", "--format", "{{.Id}}", image])
                .await
                .map_err(|_| format!("container image `{image}` is not built"))?;
        }
        Ok(())
    }

    async fn slot(&self, deadline: Instant) -> FcResult<OwnedSemaphorePermit> {
        let until = deadline.min(Instant::now() + self.settings.queue);
        tokio::time::timeout_at(until, self.permits.clone().acquire_owned())
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| {
                FcError::new(
                    ErrorCode::ConcurrencyLimited,
                    "Concurrency limit reached: too many media extractions are running",
                )
            })
    }
}

#[async_trait::async_trait]
impl MediaExtractor for ContainerMedia {
    async fn extract(
        &self,
        request: &MediaRequest,
        cancel: &CancellationToken,
    ) -> FcResult<MediaOutput> {
        check_host(&self.settings.allowed_hosts, &request.url)?;
        let deadline = request
            .deadline
            .min(Instant::now() + self.settings.max_duration);
        let mut job = None;
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(FcError::new(ErrorCode::Conflict, "request cancelled")),
            result = tokio::time::timeout_at(deadline, async {
                let bin = self.runtime().await.map_err(|e| media_unavailable(&e))?;
                self.check_images(&bin)
                    .await
                    .map_err(|e| media_unavailable(&e))?;
                remove_expired(&bin).await;
                let _slot = self.slot(deadline).await?;
                job.insert(Job::new(bin, self.settings.clone(), deadline))
                    .run(request, deadline)
                    .await
            }) => result.unwrap_or_else(|_| Err(timed_out())),
        };
        if let Some(mut job) = job {
            job.remove().await;
        }
        result
    }

    fn active(&self) -> usize {
        self.max_concurrent - self.permits.available_permits()
    }

    async fn availability(&self) -> Result<String, String> {
        let bin = self.runtime().await?;
        self.check_images(&bin).await?;
        let mut versions = Vec::new();
        for (tool, arg) in [
            (&self.settings.yt_dlp, "--version"),
            (&self.settings.ffmpeg, "-version"),
        ] {
            let args = [
                "run",
                "--rm",
                "--network",
                "none",
                "--entrypoint",
                tool.as_str(),
                self.settings.media_image.as_str(),
                arg,
            ];
            let out = runtime::cli(&bin, &args).await?;
            let version = out.lines().next().unwrap_or("").trim();
            versions.push(if version.starts_with(tool.as_str()) {
                version.to_owned()
            } else {
                format!("{tool} {version}")
            });
        }
        Ok(versions.join(", "))
    }
}

fn timed_out() -> FcError {
    FcError::new(
        ErrorCode::RequestTimeout,
        "Request Timeout: the media was not extracted within `timeout`",
    )
}

/// The policy filter on the page URL. The gateway enforces the same list on every connection.
fn check_host(allowed: &[String], url: &Url) -> FcResult<()> {
    if url.host_str().is_some_and(|h| host_allowed(allowed, h)) {
        Ok(())
    } else {
        Err(FcError::new(
            ErrorCode::UnsupportedSite,
            "We apologize for the inconvenience but we do not support this site for audio or \
             video extraction (its host is not in `media.allowed_hosts`)",
        ))
    }
}

/// What the gateway lets through: arguments, not environment, because a gateway too old to know
/// one of them must not start.
fn gateway_policy(s: &MediaSettings, denied: &[IpNet]) -> Vec<String> {
    let ports: Vec<String> = s.allowed_ports.iter().map(u16::to_string).collect();
    let mut args = vec![
        format!("--listen=0.0.0.0:{PROXY_PORT}"),
        format!("--allowed-ports={}", ports.join(",")),
        format!("--allow-hosts={}", s.allowed_hosts.join(",")),
    ];
    args.extend(deny_argument(denied));
    if !s.allow_cidrs.is_empty() {
        args.push(format!("--allow-cidrs={}", s.allow_cidrs.join(",")));
    }
    if !s.block_private_networks {
        args.push("--allow-private-networks".into());
    }
    args
}

/// One extraction's containers, network and volume.
struct Job {
    bin: String,
    settings: MediaSettings,
    id: String,
    removed: bool,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// When the extraction that created `name` is certainly over, if `name` is one of ours.
fn expires_at(name: &str) -> Option<u64> {
    let mut fields = name.strip_prefix(NAME_PREFIX)?.split('-');
    let (part, expires, id) = (fields.next()?, fields.next()?, fields.next()?);
    let ours = fields.next().is_none()
        && PARTS.contains(&part)
        && id.len() == 16
        && id.bytes().all(|b| b.is_ascii_hexdigit());
    ours.then(|| expires.parse().ok())?
}

/// Remove what extractions left behind when their process was killed. A name carries the time
/// after which its extraction can no longer be running, so nothing that another live process
/// (an `mcp` beside a `serve`) is using is ever touched.
async fn remove_expired(bin: &str) {
    let filter = format!("name={NAME_PREFIX}");
    let now = unix_now();
    for (list, remove) in [
        (
            &["ps", "-a", "--format", "{{.Names}}"][..],
            &["rm", "-f"][..],
        ),
        (
            &["network", "ls", "--format", "{{.Name}}"],
            &["network", "rm"],
        ),
        (
            &["volume", "ls", "--format", "{{.Name}}"],
            &["volume", "rm", "-f"],
        ),
    ] {
        let list: Vec<&str> = list.iter().copied().chain(["--filter", &filter]).collect();
        let Ok(names) = runtime::cli(bin, &list).await else {
            continue;
        };
        let expired: Vec<&str> = names
            .lines()
            .map(str::trim)
            .filter(|name| expires_at(name).is_some_and(|at| at < now))
            .collect();
        if expired.is_empty() {
            continue;
        }
        let remove: Vec<&str> = remove.iter().copied().chain(expired).collect();
        if let Err(e) = runtime::cli(bin, &remove).await {
            tracing::debug!(error = %e, "removing expired media containers");
        }
    }
}

impl Job {
    fn new(bin: String, settings: MediaSettings, deadline: Instant) -> Self {
        let expires = unix_now()
            + (deadline.saturating_duration_since(Instant::now()) + REMOVAL_GRACE).as_secs();
        Self {
            bin,
            settings,
            id: format!("{expires}-{:016x}", rand::random::<u64>()),
            removed: false,
        }
    }

    fn name(&self, part: &str) -> String {
        format!("{NAME_PREFIX}{part}-{}", self.id)
    }

    fn label(&self) -> String {
        format!("ferrocrawl.instance={}", self.settings.instance)
    }

    async fn cli(&self, args: &[&str]) -> FcResult<String> {
        runtime::cli(&self.bin, args)
            .await
            .map_err(|e| media_unavailable(&e))
    }

    async fn run(&self, request: &MediaRequest, deadline: Instant) -> FcResult<MediaOutput> {
        let gateway_ip = self.start_gateway().await?;
        self.cli(&[
            "volume",
            "create",
            "--label",
            &self.label(),
            &self.name("work"),
        ])
        .await?;
        let download = runtime::run(
            &self.bin,
            &self.download_args(request, gateway_ip, deadline),
        )
        .await
        .map_err(|e| media_unavailable(&e))?;
        let refusals = Refusals::parse(&self.gateway_log().await);
        // Nothing needs the network any more.
        let _ = runtime::cli(&self.bin, &["rm", "-f", &self.name("gw")]).await;
        let downloaded = match interpret_download(&download, &refusals, self.settings.max_bytes) {
            // yt-dlp reports a segment that hit the size limit as merely missing.
            Err(e) if e.code == ErrorCode::BadGateway && self.hit_size_limit(deadline).await => {
                return Err(too_large(self.settings.max_bytes));
            }
            result => result?,
        };

        let mut output = MediaOutput {
            info: downloaded.info,
            ..MediaOutput::default()
        };
        if !refusals.is_empty() {
            output.warnings.push(format!(
                "The media downloader was refused {} connection(s) by the egress policy.",
                refusals.total()
            ));
        }
        if request.audio {
            output.audio = Some(
                self.convert(&audio_command(&downloaded.files), "out.mp3", deadline)
                    .await?
                    .into_file("audio/mpeg"),
            );
        }
        if request.video {
            output.video = Some(self.video(&downloaded.files, deadline).await?);
        }
        Ok(output)
    }

    /// Start the gateway on a fresh isolated network and return its address there.
    async fn start_gateway(&self) -> FcResult<Ipv4Addr> {
        let s = &self.settings;
        let (network, gateway) = (self.name("net"), self.name("gw"));
        let label = self.label();
        let mut base = None;
        let mut last_error = String::new();
        for _ in 0..12 {
            let candidate =
                Ipv4Addr::new(10, 214, rand::random::<u8>(), rand::random::<u8>() & 0xF8);
            let subnet = format!("{candidate}/29");
            match runtime::cli(
                &self.bin,
                &[
                    "network",
                    "create",
                    "--internal",
                    "--subnet",
                    &subnet,
                    "--label",
                    &label,
                    &network,
                ],
            )
            .await
            {
                Ok(_) => {
                    base = Some(candidate);
                    break;
                }
                Err(e) => last_error = e,
            }
        }
        let base = base.ok_or_else(|| media_unavailable(&last_error))?;
        let [a, b, c, d] = base.octets();
        let gateway_ip = Ipv4Addr::new(a, b, c, d + 2);

        let mut args: Vec<String> = [
            "create",
            "--name",
            &gateway,
            "--label",
            &label,
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--read-only",
            "--pids-limit",
            "256",
            "--memory",
            "256m",
        ]
        .map(String::from)
        .to_vec();
        for (name, ip) in &s.gateway_hosts {
            args.extend(["--add-host".into(), format!("{name}:{ip}")]);
        }
        args.push(s.egress_image.clone());
        let denied = own_public_networks()
            .map_err(|e| media_unavailable(&format!("listing this machine's networks: {e}")))?;
        args.extend(gateway_policy(s, &denied));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.cli(&args).await?;
        self.cli(&[
            "network",
            "connect",
            "--ip",
            &gateway_ip.to_string(),
            &network,
            &gateway,
        ])
        .await?;
        self.cli(&["start", &gateway]).await?;
        let ready_by = Instant::now() + READY_TIMEOUT;
        loop {
            let log = self.gateway_log().await;
            if log.contains("fc-egress proxy ready") {
                return Ok(gateway_ip);
            }
            let running = self
                .cli(&["inspect", "--format", "{{.State.Running}}", &gateway])
                .await
                .is_ok_and(|state| state == "true");
            if !running || Instant::now() >= ready_by {
                tracing::warn!(%log, "the media egress gateway did not start");
                return Err(media_unavailable(
                    "the egress gateway did not start (rebuild it with `just images` if it is \
                     older than this ferrocrawl)",
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn gateway_log(&self) -> String {
        match runtime::run(&self.bin, &["logs", &self.name("gw")]).await {
            Ok(Finished { stdout, stderr, .. }) => stdout + &stderr,
            Err(_) => String::new(),
        }
    }

    /// Flags every container gets: no privileges, no writable root, bounded resources.
    fn container_args(&self, part: &str, network: &str, deadline: Instant) -> Vec<String> {
        let limit = self.settings.max_bytes;
        let mut args: Vec<String> = ["run", "--rm", "--network", network]
            .map(String::from)
            .to_vec();
        args.extend([
            "--name".into(),
            self.name(part),
            "--label".into(),
            self.label(),
        ]);
        args.extend(
            [
                "--cap-drop",
                "ALL",
                "--security-opt",
                "no-new-privileges",
                "--read-only",
                "--tmpfs",
                "/tmp:rw,noexec,nosuid,size=64m",
                "--pids-limit",
                "256",
                "--memory",
                "1g",
                "--cpus",
                "2",
            ]
            .map(String::from),
        );
        args.extend([
            "--ulimit".into(),
            format!("fsize={limit}:{limit}"),
            "-v".into(),
            format!("{}:/work", self.name("work")),
            "-w".into(),
            "/work".into(),
            "-e".into(),
            "HOME=/tmp".into(),
            // The container ends by itself even if ferrocrawl is killed.
            "--entrypoint".into(),
            "timeout".into(),
        ]);
        let secs = deadline
            .saturating_duration_since(Instant::now())
            .as_secs()
            .max(1);
        args.extend([
            self.settings.media_image.clone(),
            "-k".into(),
            "5".into(),
            secs.to_string(),
        ]);
        args
    }

    fn download_args(
        &self,
        request: &MediaRequest,
        gateway: Ipv4Addr,
        deadline: Instant,
    ) -> Vec<String> {
        let mut args = self.container_args("dl", &self.name("net"), deadline);
        // No resolver either: the gateway resolves names.
        args.splice(1..1, ["--dns".to_owned(), "127.0.0.1".to_owned()]);
        args.push(self.settings.yt_dlp.clone());
        args.extend(
            [
                "--ignore-config",
                "--no-cache-dir",
                "--no-playlist",
                "--no-exec",
                "--no-mtime",
                "--no-progress",
                // `--print` would silence the messages that explain a refusal.
                "--no-quiet",
                "--no-part",
                "--no-continue",
                "--restrict-filenames",
                "--no-write-subs",
                "--no-write-thumbnail",
                "--fixup",
                "never",
                // A blocked or missing segment must fail the download, not shorten the result.
                "--abort-on-unavailable-fragments",
                "--retries",
                "1",
                "--fragment-retries",
                "1",
                "--extractor-retries",
                "1",
                "--socket-timeout",
                "15",
                "--match-filters",
                "!is_live",
                // Segments are fetched by yt-dlp itself; ffmpeg never sees a URL.
                "--downloader",
                "native",
                "--ffmpeg-location",
                "/nonexistent",
                "--js-runtimes",
                "quickjs",
                "-o",
                "%(format_id)s.%(ext)s",
                "--no-simulate",
                "--print",
                "INFO %(.{title,description})j",
                "--print",
                "after_move:FILE %(filepath)s",
            ]
            .map(String::from),
        );
        args.extend([
            "--max-filesize".into(),
            self.settings.max_bytes.to_string(),
            "--proxy".into(),
            format!("http://{gateway}:{PROXY_PORT}"),
            "-f".into(),
            if request.video { "bv*,ba/b" } else { "ba/b" }.into(),
        ]);
        if request.skip_tls_verification {
            args.push("--no-check-certificates".into());
        }
        args.extend(["--".into(), request.url.to_string()]);
        args
    }

    /// Whether something in the work volume grew to the size limit.
    async fn hit_size_limit(&self, deadline: Instant) -> bool {
        let mut args = self.container_args("ls", "none", deadline);
        args.extend(["find", "/work", "-type", "f", "-size"].map(String::from));
        args.push(format!("+{}c", self.settings.max_bytes.saturating_sub(1)));
        runtime::cli(&self.bin, &args)
            .await
            .is_ok_and(|found| !found.is_empty())
    }

    /// Run ffmpeg over files in `/work`, with no network, and fetch what it wrote.
    async fn convert(
        &self,
        command: &[String],
        name: &str,
        deadline: Instant,
    ) -> FcResult<Converted> {
        let mut args = self.container_args("ff", "none", deadline);
        args.push(self.settings.ffmpeg.clone());
        args.extend(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"].map(String::from));
        args.extend_from_slice(command);
        args.push(format!("file:/work/{name}"));
        let finished = runtime::run(&self.bin, &args)
            .await
            .map_err(|e| media_unavailable(&e))?;
        match finished.code {
            Some(0) => {}
            Some(124) => return Err(timed_out()),
            _ if finished.stderr.contains("File too large") => {
                return Err(too_large(self.settings.max_bytes));
            }
            _ => {
                tracing::debug!(stderr = %tail(&finished.stderr), "ffmpeg failed");
                return Err(FcError::new(
                    ErrorCode::Unprocessable,
                    "the downloaded media could not be converted to the requested format",
                ));
            }
        }
        self.fetch(name).await
    }

    /// Copy a finished file out of the volume.
    async fn fetch(&self, name: &str) -> FcResult<Converted> {
        let path = NamedTempFile::new()
            .map_err(|e| {
                tracing::error!(error = %e, "creating a temporary media file");
                FcError::internal("Internal Server Error")
            })?
            .into_temp_path();
        let limit = self.settings.max_bytes;
        let args = [
            "run",
            "--rm",
            "--network",
            "none",
            "--name",
            &self.name("cp"),
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--read-only",
            "-v",
            &format!("{}:/work:ro", self.name("work")),
            "--entrypoint",
            "cat",
            &self.settings.media_image,
            &format!("/work/{name}"),
        ];
        match runtime::into_file(&self.bin, &args, &path, limit).await {
            Ok(Some(0)) => Err(FcError::new(
                ErrorCode::Unprocessable,
                "the media conversion produced nothing",
            )),
            Ok(Some(size)) => Ok(Converted { path, size }),
            Ok(None) => Err(too_large(limit)),
            Err(e) => {
                tracing::error!(error = %e, "copying media out of its container");
                Err(FcError::internal("Internal Server Error"))
            }
        }
    }

    /// Remux into MP4, or WebM for codecs MP4 can't hold. Streams are copied, so quality is
    /// what the site served.
    async fn video(&self, files: &[String], deadline: Instant) -> FcResult<MediaFile> {
        let mut last = None;
        for (name, content_type) in [("out.mp4", "video/mp4"), ("out.webm", "video/webm")] {
            match self.convert(&video_command(files), name, deadline).await {
                Ok(converted) => return Ok(converted.into_file(content_type)),
                Err(e) if e.code == ErrorCode::Unprocessable => last = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or_else(|| FcError::internal("Internal Server Error")))
    }

    fn removals(&self) -> [Vec<String>; 3] {
        let owned = |parts: &[&str]| parts.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
        let mut containers = owned(&["rm", "-f"]);
        containers.extend(["dl", "ls", "ff", "cp", "gw"].map(|part| self.name(part)));
        [
            containers,
            owned(&["network", "rm", &self.name("net")]),
            owned(&["volume", "rm", "-f", &self.name("work")]),
        ]
    }

    /// Remove every container, the network and the volume.
    async fn remove(&mut self) {
        for args in self.removals() {
            if let Err(e) = runtime::cli(&self.bin, &args).await {
                tracing::debug!(error = %e, "removing media containers");
            }
        }
        self.removed = true;
    }
}

impl Drop for Job {
    /// Cleanup for an abandoned extraction (its request was dropped).
    fn drop(&mut self) {
        if self.removed {
            return;
        }
        let (bin, removals) = (self.bin.clone(), self.removals());
        let remove = move || {
            for args in removals {
                runtime::blocking(&bin, &args);
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => drop(handle.spawn_blocking(remove)),
            Err(_) => remove(),
        }
    }
}

struct Converted {
    path: TempPath,
    size: u64,
}

impl Converted {
    fn into_file(self, content_type: &'static str) -> MediaFile {
        MediaFile {
            path: self.path,
            content_type,
            size: self.size,
        }
    }
}

fn too_large(limit: u64) -> FcError {
    FcError::new(
        ErrorCode::PayloadTooLarge,
        format!("the media exceeds the {limit}-byte limit (`media.max_bytes`)"),
    )
}

/// An ffmpeg input: a local file, through a local protocol and a self-contained demuxer.
fn input(path: &str) -> Vec<String> {
    [
        "-protocol_whitelist",
        "file,pipe",
        "-format_whitelist",
        DEMUXERS,
        "-i",
    ]
    .map(String::from)
    .into_iter()
    .chain([format!("file:{path}")])
    .collect()
}

fn audio_command(files: &[String]) -> Vec<String> {
    // The audio selection is always the last one downloaded.
    let mut args = files.last().map(|f| input(f)).unwrap_or_default();
    args.extend(
        [
            "-map",
            "0:a:0",
            "-vn",
            "-sn",
            "-dn",
            "-map_metadata",
            "-1",
            "-c:a",
            "libmp3lame",
            "-q:a",
            "2",
            "-f",
            "mp3",
        ]
        .map(String::from),
    );
    args
}

fn video_command(files: &[String]) -> Vec<String> {
    let mut args: Vec<String> = files.iter().take(2).flat_map(|f| input(f)).collect();
    args.extend(["-map", "0:v:0", "-map"].map(String::from));
    args.push(if files.len() > 1 { "1:a:0?" } else { "0:a:0?" }.into());
    args.extend(
        [
            "-sn",
            "-dn",
            "-map_metadata",
            "-1",
            "-c",
            "copy",
            "-movflags",
            "+faststart",
        ]
        .map(String::from),
    );
    args
}

/// Connections the gateway refused, read from its log.
#[derive(Debug, Default, PartialEq, Eq)]
struct Refusals {
    /// Blocked by the address, port or scheme policy.
    policy: Vec<String>,
    /// Blocked by the host allowlist.
    host: Vec<String>,
}

impl Refusals {
    fn parse(log: &str) -> Self {
        let mut refusals = Self::default();
        for line in log.lines().filter(|l| l.contains(REFUSED)) {
            let Some((_, fields)) = line.split_once(REFUSED) else {
                continue;
            };
            let reason = fields
                .split_once("reason=")
                .map_or("", |(_, r)| r)
                .trim()
                .to_owned();
            // The kind is written before any text a site controls.
            if fields.starts_with(" kind=\"policy\"") {
                refusals.policy.push(reason);
            } else if fields.starts_with(" kind=\"host\"") {
                refusals.host.push(reason);
            }
        }
        refusals
    }

    fn is_empty(&self) -> bool {
        self.total() == 0
    }

    fn total(&self) -> usize {
        self.policy.len() + self.host.len()
    }

    /// The documented error for a download that failed after being refused a connection.
    fn error(&self) -> Option<FcError> {
        let (kind, reason) = self
            .policy
            .first()
            .map(|r| ("egress_policy", r))
            .or_else(|| self.host.first().map(|r| ("host_not_allowed", r)))?;
        Some(
            FcError::new(
                ErrorCode::UrlBlocked,
                format!("the media redirects to or is served from a blocked destination: {reason}"),
            )
            .with_details(json!({ "reason": kind })),
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Downloaded {
    /// Paths in the work volume, in selection order.
    files: Vec<String>,
    info: MediaInfo,
}

fn tail(text: &str) -> &str {
    let start = text.len().saturating_sub(400);
    let start = (start..text.len())
        .find(|i| text.is_char_boundary(*i))
        .unwrap_or(text.len());
    &text[start..]
}

/// Turn yt-dlp's exit into downloaded files or a documented error.
fn interpret_download(run: &Finished, refusals: &Refusals, max_bytes: u64) -> FcResult<Downloaded> {
    let mut files: Vec<String> = Vec::new();
    let mut info = MediaInfo::default();
    for line in run.stdout.lines() {
        if let Some(path) = line.strip_prefix("FILE ") {
            let path = path.trim().to_owned();
            if is_work_file(&path) && !files.contains(&path) {
                files.push(path);
            }
        } else if let Some(raw) = line.strip_prefix("INFO ")
            && let Ok(value) = serde_json::from_str::<Value>(raw)
        {
            let text = |key: &str| value[key].as_str().map(str::to_owned);
            info.title = text("title");
            info.description = text("description");
        }
    }
    if run.code == Some(0) && !files.is_empty() {
        return Ok(Downloaded { files, info });
    }
    if run.code == Some(124) {
        return Err(timed_out());
    }
    if let Some(e) = refusals.error() {
        return Err(e);
    }
    let output = format!("{}\n{}", run.stdout, run.stderr);
    if output.contains("larger than max-filesize") || output.contains("File too large") {
        return Err(too_large(max_bytes));
    }
    if output.contains("Unsupported URL") || output.contains("does not pass filter") {
        return Err(FcError::new(
            ErrorCode::UnsupportedSite,
            "no downloadable audio or video was found at this URL (live streams are not supported)",
        ));
    }
    tracing::debug!(code = ?run.code, stderr = %tail(&run.stderr), "yt-dlp failed");
    Err(FcError::new(
        ErrorCode::BadGateway,
        "the media could not be downloaded",
    ))
}

/// A plain file name directly in the work volume.
fn is_work_file(path: &str) -> bool {
    path.strip_prefix("/work/").is_some_and(|name| {
        !name.is_empty() && !name.contains('/') && !name.starts_with('.') && !name.starts_with('-')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finished(code: i32, stdout: &str, stderr: &str) -> Finished {
        Finished {
            code: Some(code),
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    const LOG: &str = "2026-11-24T00:00:00Z  INFO fc_egress: fc-egress proxy ready listen=0.0.0.0:3128\n\
        2026-11-24T00:00:01Z  INFO fc_egress: egress proxy refused a request kind=\"unreachable\" reason=could not resolve or reach the target\n\
        2026-11-24T00:00:01Z  INFO fc_egress: egress proxy refused a request kind=\"host\" reason=host \"x kind=\\\"policy\\\"\" is not in the host allowlist\n";

    #[test]
    fn refusals_are_read_from_the_log_and_cannot_be_forged_by_a_host_name() {
        let refusals = Refusals::parse(LOG);
        assert_eq!((refusals.policy.len(), refusals.host.len()), (0, 1));
        let err = refusals.error().unwrap();
        assert_eq!(err.code, ErrorCode::UrlBlocked);
        assert_eq!(err.details.unwrap()["reason"], "host_not_allowed");
        let log = "egress proxy refused a request kind=\"policy\" reason=destination 169.254.169.254 is in a blocked address range";
        let err = Refusals::parse(log).error().unwrap();
        assert_eq!(err.details.unwrap()["reason"], "egress_policy");
        assert!(err.message.contains("169.254.169.254"));
        assert_eq!(Refusals::parse("nothing").error().map(|e| e.code), None);
    }

    #[tokio::test]
    async fn running_extractions_are_counted() {
        let settings = MediaSettings::from_config(&Config::default());
        let media = ContainerMedia::with_runtime("true", settings, 2);
        assert_eq!(media.active(), 0);
        let slot = media.slot(Instant::now() + Duration::from_secs(5)).await;
        assert_eq!(media.active(), 1);
        drop(slot);
        assert_eq!(media.active(), 0);
    }

    #[tokio::test]
    async fn only_names_of_finished_extractions_count_as_expired() {
        let deadline = Instant::now() + Duration::from_secs(30);
        let settings = MediaSettings::from_config(&Config::default());
        let mut job = Job::new("true".into(), settings, deadline);
        job.removed = true;
        for part in PARTS {
            let at = expires_at(&job.name(part)).unwrap();
            // Never before the deadline plus the time removal may take.
            assert!(
                at >= unix_now() + 30 + REMOVAL_GRACE.as_secs() - 1,
                "{part}"
            );
        }
        assert_eq!(
            expires_at("ferrocrawl-media-gw-17-0123456789abcdef"),
            Some(17)
        );
        for other in [
            "ferrocrawl-media-canary-0123abcd",
            "ferrocrawl-media-gw-0123456789abcdef",
            "ferrocrawl-media-gw-17-0123456789abcdef-x",
            "ferrocrawl-media-gw-17-0123456789abcdeg",
            "ferrocrawl-media-other-17-0123456789abcdef",
            "ferrocrawl-gw-17-0123456789abcdef",
            "x-ferrocrawl-media-gw-17-0123456789abcdef",
        ] {
            assert_eq!(expires_at(other), None, "{other}");
        }
    }

    #[test]
    fn download_outcomes_map_to_documented_codes() {
        let none = Refusals::default();
        let ok = finished(
            0,
            "INFO {\"title\": \"T\", \"description\": null}\nFILE /work/a.mp4\nFILE /work/b.m4a\nFILE /work/a.mp4\nFILE /etc/passwd\nFILE /work/../x\n",
            "",
        );
        let got = interpret_download(&ok, &none, 1).unwrap();
        assert_eq!(got.files, ["/work/a.mp4", "/work/b.m4a"]);
        assert_eq!(got.info.title.as_deref(), Some("T"));
        // A refused connection that didn't matter doesn't fail a complete download.
        assert!(interpret_download(&ok, &Refusals::parse(LOG), 1).is_ok());
        for (run, refusals, code) in [
            (
                finished(1, "", "boom"),
                Refusals::parse(LOG),
                ErrorCode::UrlBlocked,
            ),
            (
                finished(1, "", "boom"),
                Refusals::default(),
                ErrorCode::BadGateway,
            ),
            (
                finished(124, "", ""),
                Refusals::parse(LOG),
                ErrorCode::RequestTimeout,
            ),
            (
                finished(
                    0,
                    "File is larger than max-filesize (2 bytes > 1 bytes). Aborting.",
                    "",
                ),
                Refusals::default(),
                ErrorCode::PayloadTooLarge,
            ),
            (
                finished(1, "", "OSError: [Errno 27] File too large"),
                Refusals::default(),
                ErrorCode::PayloadTooLarge,
            ),
            (
                finished(1, "", "ERROR: Unsupported URL: http://x"),
                Refusals::default(),
                ErrorCode::UnsupportedSite,
            ),
            (
                finished(0, "", ""),
                Refusals::default(),
                ErrorCode::BadGateway,
            ),
        ] {
            let err = interpret_download(&run, &refusals, 1).unwrap_err();
            assert_eq!(err.code, code, "{run:?}");
        }
    }

    #[test]
    fn ffmpeg_only_ever_gets_local_files_through_local_protocols() {
        let files = ["/work/v.mp4".to_owned(), "/work/a.m4a".into()];
        for command in [audio_command(&files), video_command(&files)] {
            for (i, arg) in command.iter().enumerate() {
                if arg == "-i" {
                    assert!(command[i + 1].starts_with("file:/work/"), "{command:?}");
                    assert_eq!(&command[i - 4..i - 2], ["-protocol_whitelist", "file,pipe"]);
                }
            }
        }
        let demuxers: Vec<&str> = DEMUXERS.split(',').collect();
        for playlist in ["hls", "dash", "concat", "lavfi", "rtsp", "sdp", "image2"] {
            assert!(!demuxers.contains(&playlist), "{playlist}");
        }
    }

    #[test]
    fn the_gateway_is_told_the_whole_policy() {
        let mut s = MediaSettings::from_config(&Config::default());
        let own = ["2600:1:2:3::/64".parse().unwrap()];
        let args = gateway_policy(&s, &own);
        assert!(
            args.contains(&"--deny-cidrs=2600:1:2:3::/64".to_owned()),
            "{args:?}"
        );
        assert!(
            args.iter()
                .any(|a| a.starts_with("--allow-hosts=") && a.len() > 20)
        );
        assert!(
            !args
                .iter()
                .any(|a| a.contains("allow-cidrs") || a.contains("allow-private"))
        );
        s.allow_cidrs = vec!["10.0.0.1/32".into()];
        s.block_private_networks = false;
        let args = gateway_policy(&s, &[]);
        assert!(args.contains(&"--allow-cidrs=10.0.0.1/32".to_owned()));
        assert!(args.contains(&"--allow-private-networks".to_owned()));
        assert!(!args.iter().any(|a| a.contains("deny")));
    }

    #[test]
    fn the_downloader_gets_the_proxy_and_no_other_way_out() {
        let config = Config::default();
        let job = Job {
            bin: "true".into(),
            settings: MediaSettings::from_config(&config),
            id: "x".into(),
            removed: true,
        };
        let request = MediaRequest {
            url: Url::parse("https://youtube.com/watch?v=1").unwrap(),
            audio: true,
            video: false,
            skip_tls_verification: false,
            deadline: tokio::time::Instant::now() + Duration::from_secs(30),
        };
        let args = job.download_args(&request, Ipv4Addr::new(10, 214, 0, 2), request.deadline);
        let pair = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .map(|i| args[i + 1].as_str())
        };
        assert_eq!(pair("--network"), Some("ferrocrawl-media-net-x"));
        assert_eq!(pair("--dns"), Some("127.0.0.1"));
        assert_eq!(pair("--proxy"), Some("http://10.214.0.2:3128"));
        assert_eq!(pair("--cap-drop"), Some("ALL"));
        assert!(args.contains(&"--read-only".to_owned()));
        assert!(args.contains(&"--abort-on-unavailable-fragments".to_owned()));
        assert!(!args.contains(&"--no-check-certificates".to_owned()));
        assert_eq!(args[args.len() - 2..], ["--", request.url.as_str()]);
        let offline = job.container_args("ff", "none", request.deadline);
        assert_eq!(offline[2..4], ["--network", "none"]);
    }

    #[tokio::test]
    async fn hosts_outside_the_allowlist_are_refused_before_anything_runs() {
        let media = ContainerMedia::with_runtime(
            "definitely-not-a-runtime",
            MediaSettings::from_config(&Config::default()),
            1,
        );
        let request = |url: &str| MediaRequest {
            url: Url::parse(url).unwrap(),
            audio: true,
            video: true,
            skip_tls_verification: false,
            deadline: Instant::now() + Duration::from_secs(5),
        };
        let cancel = CancellationToken::new();
        for url in [
            "https://example.com/v.mp4",
            "https://youtube.com.evil.test/",
            "http://169.254.169.254/",
        ] {
            let err = media.extract(&request(url), &cancel).await.unwrap_err();
            assert_eq!(err.code, ErrorCode::UnsupportedSite, "{url}");
        }
        // An allowed host with no usable runtime is the documented unavailability error.
        let err = media
            .extract(&request("https://www.youtube.com/watch?v=1"), &cancel)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::BrowserEgressUnavailable);
    }

    #[tokio::test]
    async fn sandbox_none_disables_media() {
        let mut config = Config::default();
        config.security.sandbox = "none".into();
        let media = ContainerMedia::from_config(&config);
        let reason = media.availability().await.unwrap_err();
        assert!(reason.contains("sandbox"), "{reason}");
    }
}

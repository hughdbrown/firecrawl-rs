//! What the interact service needs from this machine: the guarded way out for sandboxed code and
//! the key its replay state is sealed with.

use std::io::{Read as _, Write as _};
use std::path::Path;
use std::sync::Arc;

use fc_core::config::Config;
use fc_core::sandbox::{SandboxDialer, SandboxService, SandboxStream};
use fc_core::{FcError, FcResult};
use fc_egress::EgressProxy;
use fc_net::{GuardedResolver, SystemLookup};
use fc_policy::EgressPolicy;

const STREAM_BUFFER: usize = 64 * 1024;
const KEY_FILE: &str = "interact.key";

/// Opens connections to an enforcing proxy in this process: sandboxed code has no other network.
#[derive(Debug)]
pub struct Egress(EgressProxy);

impl Egress {
    /// Enforcing this configuration's egress policy.
    pub fn new(config: &Config) -> FcResult<Self> {
        let policy = Arc::new(EgressPolicy::from_config(config)?);
        let resolver = GuardedResolver::new(Arc::new(SystemLookup), policy.clone());
        Ok(Self(EgressProxy::new(policy, resolver)))
    }
}

#[async_trait::async_trait]
impl SandboxDialer for Egress {
    async fn dial(&self, service: SandboxService) -> FcResult<Box<dyn SandboxStream>> {
        match service {
            SandboxService::Egress => {
                let (theirs, ours) = tokio::io::duplex(STREAM_BUFFER);
                let proxy = self.0.clone();
                tokio::spawn(async move { proxy.serve_stream(ours).await });
                Ok(Box::new(theirs))
            }
            SandboxService::Cdp => Err(FcError::internal("the egress proxy serves no DevTools")),
        }
    }
}

/// The secret replay state is sealed with: `storage.signing_secret`, or a random one kept beside
/// the stored data, readable by its owner only. A CLI command continues what an earlier one
/// left, so the key must outlive the process.
pub fn replay_secret(config: &Config, data_dir: &Path) -> String {
    if !config.storage.signing_secret.is_empty() {
        return config.storage.signing_secret.clone();
    }
    key_file(&data_dir.join(KEY_FILE)).unwrap_or_else(|e| {
        tracing::warn!(
            "no interact key in {}: {e}; scrapes can be continued by this process only",
            data_dir.display()
        );
        String::new()
    })
}

fn key_file(path: &Path) -> std::io::Result<String> {
    match read_key(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        read => return read,
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let key = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    // Written elsewhere and linked into place, so another process never reads half a key.
    let draft = path.with_extension(uuid::Uuid::new_v4().simple().to_string());
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(&draft)?.write_all(key.as_bytes())?;
    let linked = std::fs::hard_link(&draft, path);
    std::fs::remove_file(&draft)?;
    match linked {
        Ok(()) => Ok(key),
        // Another process was first.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => read_key(path),
        Err(e) => Err(e),
    }
}

fn read_key(path: &Path) -> std::io::Result<String> {
    let mut key = String::new();
    std::fs::File::open(path)?.read_to_string(&mut key)?;
    if key.len() < 32 {
        return Err(std::io::Error::other("the key file is damaged; delete it"));
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_private_stable_and_shared_by_processes_that_start_together() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::default();
        let keys: Vec<String> = std::thread::scope(|s| {
            let start = || replay_secret(&config, &dir.path().join("data"));
            let threads: Vec<_> = (0..8).map(|_| s.spawn(start)).collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert_eq!(keys[0].len(), 64);
        assert!(keys.iter().all(|k| *k == keys[0]));
        let left: Vec<_> = std::fs::read_dir(dir.path().join("data"))
            .unwrap()
            .collect();
        assert_eq!(left.len(), 1, "{left:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let meta = std::fs::metadata(dir.path().join("data").join(KEY_FILE)).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn a_configured_secret_is_used_and_a_damaged_key_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        std::fs::write(dir.path().join(KEY_FILE), "short").unwrap();
        assert_eq!(replay_secret(&config, dir.path()), "");
        config.storage.signing_secret = "s".into();
        assert_eq!(replay_secret(&config, dir.path()), "s");
    }

    #[tokio::test]
    async fn the_way_out_enforces_the_egress_policy() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let egress = Egress::new(&Config::default()).unwrap();
        let mut stream = egress.dial(SandboxService::Egress).await.unwrap();
        stream
            .write_all(b"CONNECT 169.254.169.254:80 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
        assert!(egress.dial(SandboxService::Cdp).await.is_err());
    }
}

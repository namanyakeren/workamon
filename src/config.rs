use std::env;
use std::path::PathBuf;

use anyhow::{Context, Result};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_PASSWORD: &str = "workamon";

#[derive(Clone)]
pub struct Config {
    pub addr: String,
    pub username: String,
    pub password: String,
    pub db_path: PathBuf,
    pub db_max_bytes: u64,
    pub sample_secs: u64,
    pub container_sample_secs: u64,
    pub host_root: PathBuf,
    pub host_exec: bool,
    pub terminal_user: Option<String>,
    pub docker_enabled: bool,
    pub session_hours: i64,
    pub log_retention_days: i64,
    pub cloudflare_api_token: Option<String>,
    pub cloudflare_zone_id: Option<String>,
    pub cloudflare_apps: Vec<CloudflareApp>,
}

#[derive(Debug, Clone)]
pub struct CloudflareApp {
    pub name: String,
    pub hostname: String,
    pub access_log: Option<PathBuf>,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let addr = env::var("WORKAMON_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".into());
        let username = env::var("WORKAMON_USER").unwrap_or_else(|_| "admin".into());
        let password = env::var("WORKAMON_PASSWORD").unwrap_or_else(|_| DEFAULT_PASSWORD.into());
        let db_path =
            PathBuf::from(env::var("WORKAMON_DB").unwrap_or_else(|_| "data/workamon.db".into()));
        let db_max_mb = env::var("WORKAMON_DB_MAX_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(10)
            .clamp(1, 512);
        let sample_secs = env::var("WORKAMON_SAMPLE_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(30)
            .clamp(5, 3600);
        let container_sample_secs = env::var("WORKAMON_CONTAINER_SAMPLE_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(300)
            .clamp(sample_secs, 86_400);
        let host_root =
            PathBuf::from(env::var("WORKAMON_HOST_ROOT").unwrap_or_else(|_| "/".into()));
        let host_exec = env::var("WORKAMON_HOST_EXEC")
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "on" | "yes"
                )
            })
            .unwrap_or(false);
        let terminal_user = env::var("WORKAMON_TERMINAL_USER")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let docker_enabled = env::var("WORKAMON_DOCKER")
            .map(|v| {
                !matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "off" | "no"
                )
            })
            .unwrap_or(true);
        let session_hours = env::var("WORKAMON_SESSION_HOURS")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(168)
            .clamp(1, 24 * 365);
        let log_retention_days = env::var("WORKAMON_LOG_RETENTION_DAYS")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(14)
            .clamp(1, 3650);
        let cloudflare_api_token = env::var("WORKAMON_CLOUDFLARE_API_TOKEN")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let cloudflare_zone_id = env::var("WORKAMON_CLOUDFLARE_ZONE_ID")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let cloudflare_apps =
            parse_cloudflare_apps(&env::var("WORKAMON_CLOUDFLARE_APPS").unwrap_or_default())?;

        if username.trim().is_empty() {
            anyhow::bail!("WORKAMON_USER tidak boleh kosong");
        }
        if password.is_empty() {
            anyhow::bail!("WORKAMON_PASSWORD tidak boleh kosong");
        }

        Ok(Self {
            addr,
            username,
            password,
            db_path,
            db_max_bytes: db_max_mb * 1024 * 1024,
            sample_secs,
            container_sample_secs,
            host_root,
            host_exec,
            terminal_user,
            docker_enabled,
            session_hours,
            log_retention_days,
            cloudflare_api_token,
            cloudflare_zone_id,
            cloudflare_apps,
        })
    }

    pub fn db_max_mb(&self) -> u64 {
        self.db_max_bytes / (1024 * 1024)
    }

    /// Folder host yang benar-benar ada. Di container biasanya `/host`, saat
    /// dijalankan langsung di Raspberry Pi cukup `/`.
    pub fn resolved_host_root(&self) -> PathBuf {
        if self.host_root.is_dir() {
            self.host_root.clone()
        } else {
            PathBuf::from("/")
        }
    }

    pub fn uses_default_password(&self) -> bool {
        self.password == DEFAULT_PASSWORD
    }

    pub fn validate_db_dir(&self) -> Result<()> {
        if let Some(parent) = self.db_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("gagal membuat folder database {}", parent.display()))?;
        }
        Ok(())
    }
}

fn parse_cloudflare_apps(raw: &str) -> Result<Vec<CloudflareApp>> {
    let mut apps = Vec::new();
    for entry in raw
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
    {
        let (name, hostname) = entry
            .split_once('=')
            .context("WORKAMON_CLOUDFLARE_APPS harus berformat Nama=hostname")?;
        let name = name.trim();
        let (hostname, access_log) = match hostname.split_once('|') {
            Some((hostname, path)) => {
                let path = PathBuf::from(path.trim());
                if !path.is_absolute() {
                    anyhow::bail!("path access log harus absolut: {entry}");
                }
                (hostname, Some(path))
            }
            None => (hostname, None),
        };
        let hostname = hostname.trim().trim_end_matches('.').to_ascii_lowercase();
        if name.is_empty() || !valid_hostname(&hostname) {
            anyhow::bail!("nama aplikasi atau hostname Cloudflare tidak valid: {entry}");
        }
        if apps
            .iter()
            .any(|app: &CloudflareApp| app.hostname == hostname)
        {
            anyhow::bail!("hostname Cloudflare didaftarkan lebih dari sekali: {hostname}");
        }
        if access_log.is_some() && apps.iter().any(|app| app.access_log == access_log) {
            anyhow::bail!("gunakan file access log yang berbeda untuk setiap hostname: {entry}");
        }
        apps.push(CloudflareApp {
            name: name.to_string(),
            hostname,
            access_log,
        });
    }
    Ok(apps)
}

fn valid_hostname(hostname: &str) -> bool {
    hostname.contains('.')
        && hostname.len() <= 253
        && hostname.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

impl Config {
    pub fn cloudflare_analytics_enabled(&self) -> bool {
        self.cloudflare_api_token.is_some()
            && self.cloudflare_zone_id.is_some()
            && !self.cloudflare_apps.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloudflare_apps_parse_names_and_normalize_hostnames() {
        let apps = parse_cloudflare_apps(
            "Blog=Blog.Example.com.|/var/log/blog.log, Family=family.example.com",
        )
        .unwrap();
        assert_eq!(apps[0].name, "Blog");
        assert_eq!(apps[0].hostname, "blog.example.com");
        assert_eq!(
            apps[0].access_log.as_deref(),
            Some(std::path::Path::new("/var/log/blog.log"))
        );
        assert_eq!(apps[1].hostname, "family.example.com");
    }

    #[test]
    fn cloudflare_apps_reject_bad_and_duplicate_hostnames() {
        assert!(parse_cloudflare_apps("Blog=not a hostname").is_err());
        assert!(parse_cloudflare_apps("One=app.example.com,Two=APP.example.com").is_err());
        assert!(parse_cloudflare_apps("Blog=blog.example.com|relative.log").is_err());
        assert!(
            parse_cloudflare_apps(
                "One=app.example.com|/shared.log,Two=other.example.com|/shared.log"
            )
            .is_err()
        );
    }

    #[test]
    fn cloudflare_apps_can_be_empty() {
        assert!(parse_cloudflare_apps("  ,, ").unwrap().is_empty());
    }
}

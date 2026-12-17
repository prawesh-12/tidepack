//! Credentials and region for `s3://` remotes when the `AWS_*`
//! environment leaves them out ([ADR 0033]).
//!
//! `object_store` reads only environment variables, the EC2 instance
//! role and container credentials. Most people set AWS up with the AWS
//! CLI instead (`aws configure`, `aws login`, `aws sso login`), which
//! keeps credentials in `~/.aws`. So when no keys are in the
//! environment, the AWS CLI is asked for them, and when no region is
//! set, the bucket is asked for its own.
//!
//! [ADR 0033]: https://github.com/prawesh-12/tidepack/blob/main/docs/adr/0033-aws-credentials-and-region.md

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock, PoisonError};

use object_store::ClientOptions;

/// Keys the AWS CLI handed over. Never printed: `Debug` shows nothing.
pub(crate) struct CliKeys {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl fmt::Debug for CliKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CliKeys(..)")
    }
}

/// The `credential_process` JSON that `aws configure export-credentials
/// --format process` prints.
#[derive(serde::Deserialize)]
struct ProcessCredentials {
    #[serde(rename = "Version")]
    version: u8,
    #[serde(rename = "AccessKeyId")]
    access_key_id: String,
    #[serde(rename = "SecretAccessKey")]
    secret_access_key: String,
    #[serde(rename = "SessionToken")]
    session_token: Option<String>,
}

fn env_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

/// Whether the environment already names a credential source that
/// `object_store` reads: keys, a web identity token, or container
/// credentials.
fn env_has_credentials() -> bool {
    [
        "AWS_ACCESS_KEY_ID",
        "AWS_WEB_IDENTITY_TOKEN_FILE",
        "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
        "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    ]
    .iter()
    .any(|name| env_set(name))
}

/// Keys from the AWS CLI, once per process, when the environment has
/// none. `None` leaves `object_store`'s own chain (the EC2 instance
/// role) to find them.
pub(crate) fn cli_keys() -> Option<&'static CliKeys> {
    static KEYS: OnceLock<Option<CliKeys>> = OnceLock::new();
    KEYS.get_or_init(|| {
        if env_has_credentials() {
            return None;
        }
        keys_from(OsStr::new("aws"))
    })
    .as_ref()
}

/// Run `<aws> configure export-credentials --format process` and read
/// its reply. The keys travel over a pipe, never in argv or the
/// environment; stderr is discarded so nothing the CLI says about them
/// is echoed.
pub(crate) fn keys_from(aws: &OsStr) -> Option<CliKeys> {
    let output = Command::new(aws)
        .args(["configure", "export-credentials", "--format", "process"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        tracing::debug!("the AWS CLI gave no credentials");
        return None;
    }
    let reply: ProcessCredentials = serde_json::from_slice(&output.stdout).ok()?;
    if reply.version != 1 || reply.access_key_id.is_empty() {
        return None;
    }
    tracing::debug!("using credentials from the AWS CLI");
    Some(CliKeys {
        access_key_id: reply.access_key_id,
        secret_access_key: reply.secret_access_key,
        session_token: reply.session_token.filter(|token| !token.is_empty()),
    })
}

/// What S3 said about a bucket's region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Region {
    /// The bucket lives here.
    Found(String),
    /// S3 has no bucket by that name.
    NoSuchBucket,
    /// Not asked (a region or endpoint is set) or no answer: keep
    /// `object_store`'s default.
    Unknown,
}

/// The bucket's region, asked of S3 once per bucket per process, when
/// neither `AWS_REGION` nor `AWS_DEFAULT_REGION` is set and no custom
/// endpoint is in use.
pub(crate) fn bucket_region(bucket: &str) -> Region {
    if env_set("AWS_REGION") || env_set("AWS_DEFAULT_REGION") || custom_endpoint() {
        return Region::Unknown;
    }
    static REGIONS: OnceLock<Mutex<HashMap<String, Region>>> = OnceLock::new();
    let regions = REGIONS.get_or_init(Mutex::default);
    if let Some(known) = regions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(bucket)
    {
        return known.clone();
    }
    // `resolve_bucket_region` is async and callers may already be inside
    // a runtime, so it runs on its own thread with its own runtime.
    let found = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return Region::Unknown;
                };
                match runtime.block_on(object_store::aws::resolve_bucket_region(
                    bucket,
                    &ClientOptions::new(),
                )) {
                    Ok(region) => Region::Found(region),
                    // The only error that names a missing bucket.
                    Err(error) if error.to_string().contains("not found") => Region::NoSuchBucket,
                    Err(_) => Region::Unknown,
                }
            })
            .join()
            .unwrap_or(Region::Unknown)
    });
    tracing::debug!(?found, "bucket region");
    regions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(bucket.to_owned(), found.clone());
    found
}

fn custom_endpoint() -> bool {
    env_set("AWS_ENDPOINT") || env_set("AWS_ENDPOINT_URL")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A fake `aws` that prints `reply` and exits with `code`.
    fn fake_aws(dir: &std::path::Path, reply: &str, code: i32) -> std::path::PathBuf {
        let path = dir.join(format!("aws-{code}"));
        std::fs::write(
            &path,
            format!("#!/bin/sh\ncat <<'EOF'\n{reply}\nEOF\nexit {code}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// The keys come from the CLI's process JSON; a failing CLI, a
    /// missing one, or a reply in another shape gives none.
    #[test]
    fn keys_from_the_aws_cli() {
        let dir = tidepack_testkit::TestEnv::new();
        // Built from pieces: never a credential-shaped literal.
        let id = ["AK", "IA", "TESTONLY", "0000"].concat();
        let secret = ["not", "-a-", "real", "-secret"].concat();
        let reply = format!(
            r#"{{"Version": 1, "AccessKeyId": "{id}", "SecretAccessKey": "{secret}", "SessionToken": "tok", "Expiration": "2026-12-17T12:00:00+00:00"}}"#
        );
        let keys = keys_from(fake_aws(dir.root.path(), &reply, 0).as_os_str()).unwrap();
        assert_eq!(keys.access_key_id, id);
        assert_eq!(keys.secret_access_key, secret);
        assert_eq!(keys.session_token.as_deref(), Some("tok"));
        assert_eq!(format!("{keys:?}"), "CliKeys(..)");

        assert!(keys_from(fake_aws(dir.root.path(), &reply, 255).as_os_str()).is_none());
        assert!(keys_from(fake_aws(dir.root.path(), "not json", 0).as_os_str()).is_none());
        let version_two = reply.replace(r#""Version": 1"#, r#""Version": 2"#);
        let dir2 = dir.root.path().join("v2");
        std::fs::create_dir(&dir2).unwrap();
        assert!(keys_from(fake_aws(&dir2, &version_two, 0).as_os_str()).is_none());
        assert!(keys_from(dir.root.path().join("no-such-aws").as_os_str()).is_none());
    }
}

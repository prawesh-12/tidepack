//! Push over a real `ssh` into an OpenSSH server in Docker, through
//! Toxiproxy adding latency and cutting the connection once. Runs only
//! with `TIDEPACK_DOCKER_TESTS=1`.
//!
//! The server's host key is learned with `ssh-keyscan` into a known-hosts
//! file of the test's own, the way a user checks it once by hand; host-key
//! checking stays on.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tidepack_testkit::{TestEnv, tidepack_binary};

const SSHD_IMAGE: &str = "tidepack-test-sshd:trixie";
const TOXIPROXY_IMAGE: &str = "ghcr.io/shopify/toxiproxy:2.12.0";

fn docker(args: &[&str]) -> Output {
    Command::new("docker").args(args).output().unwrap()
}

fn docker_ok(args: &[&str]) -> String {
    let output = docker(args);
    assert!(
        output.status.success(),
        "docker {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Containers and a network, removed when the test ends however it ends.
struct Lab {
    name: String,
}

impl Drop for Lab {
    fn drop(&mut self) {
        for container in ["sshd", "toxiproxy"] {
            let _ = docker(&["rm", "-f", &format!("{}-{container}", self.name)]);
        }
        let _ = docker(&["network", "rm", &self.name]);
    }
}

fn build_sshd_image() {
    let dockerfile = "FROM debian:trixie-slim\n\
        RUN apt-get update && apt-get install -y --no-install-recommends openssh-server \
            && rm -rf /var/lib/apt/lists/* && mkdir -p /run/sshd \
            && useradd -m -s /bin/sh tp && mkdir -p /home/tp/.ssh\n\
        CMD [\"/bin/sh\", \"-c\", \"ssh-keygen -A && cp /keys/authorized_keys /home/tp/.ssh/ \
            && chown -R tp /home/tp/.ssh && chmod 700 /home/tp/.ssh \
            && chmod 600 /home/tp/.ssh/authorized_keys && exec /usr/sbin/sshd -D -e\"]\n";
    use std::io::Write;
    let mut child = Command::new("docker")
        .args(["build", "-q", "-t", SSHD_IMAGE, "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(dockerfile.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success(), "building the sshd image");
}

fn tidepack(env: &TestEnv, dir: &Path, args: &[&str], ssh: &str) -> Output {
    env.cmd()
        .current_dir(dir)
        .args(args)
        .env("TIDEPACK_SSH_COMMAND", ssh)
        .output()
        .unwrap()
}

fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

fn toxiproxy_cli(lab: &Lab, args: &[&str]) {
    let container = format!("{}-toxiproxy", lab.name);
    let mut all = vec!["exec", container.as_str(), "/toxiproxy-cli"];
    all.extend_from_slice(args);
    docker_ok(&all);
}

#[test]
fn real_ssh_with_toxiproxy() {
    if std::env::var_os("TIDEPACK_DOCKER_TESTS").is_none_or(|value| value != "1") {
        eprintln!("skipped: set TIDEPACK_DOCKER_TESTS=1 to run");
        return;
    }
    let env = TestEnv::new();
    let keys = env.root().join("keys");
    fs::create_dir_all(&keys).unwrap();
    let key = keys.join("id_ed25519");
    let status = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .status()
        .unwrap();
    assert!(status.success());
    fs::copy(key.with_extension("pub"), keys.join("authorized_keys")).unwrap();
    fs::set_permissions(&keys, fs::Permissions::from_mode(0o755)).unwrap();

    build_sshd_image();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let lab = Lab {
        name: format!("tidepack-test-{}-{nanos}", std::process::id()),
    };
    docker_ok(&["network", "create", &lab.name]);
    let binary = tidepack_binary();
    docker_ok(&[
        "run",
        "-d",
        "--name",
        &format!("{}-sshd", lab.name),
        "--network",
        &lab.name,
        "-v",
        &format!("{}:/usr/local/bin/tidepack:ro", binary.display()),
        "-v",
        &format!("{}:/keys:ro", keys.display()),
        SSHD_IMAGE,
    ]);
    docker_ok(&[
        "run",
        "-d",
        "--name",
        &format!("{}-toxiproxy", lab.name),
        "--network",
        &lab.name,
        "-p",
        "127.0.0.1::22000",
        TOXIPROXY_IMAGE,
    ]);
    let port = docker_ok(&["port", &format!("{}-toxiproxy", lab.name), "22000"])
        .rsplit(':')
        .next()
        .unwrap()
        .to_owned();
    toxiproxy_cli(
        &lab,
        &[
            "create",
            "-l",
            "0.0.0.0:22000",
            "-u",
            &format!("{}-sshd:22", lab.name),
            "ssh",
        ],
    );
    toxiproxy_cli(
        &lab,
        &["toxic", "add", "-t", "latency", "-a", "latency=100", "ssh"],
    );

    // Learn the host key once, as a user would by hand.
    let known_hosts = keys.join("known_hosts");
    let mut scanned = String::new();
    for _ in 0..60 {
        let output = Command::new("ssh-keyscan")
            .args(["-p", &port, "-t", "ed25519", "127.0.0.1"])
            .output()
            .unwrap();
        scanned = String::from_utf8_lossy(&output.stdout).into_owned();
        if !scanned.trim().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    assert!(!scanned.trim().is_empty(), "sshd never answered");
    fs::write(&known_hosts, scanned).unwrap();
    let ssh = format!(
        "ssh -F /dev/null -i {} -o IdentitiesOnly=yes -o IdentityAgent=none -o UserKnownHostsFile={}",
        key.display(),
        known_hosts.display()
    );

    let ws = env.workspace("shop-api");
    let run_ok = |args: &[&str]| {
        let output = tidepack(&env, &ws, args, &ssh);
        assert!(
            output.status.success(),
            "tidepack {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    run_ok(&["init"]);
    for n in 0..3u64 {
        let file: PathBuf = ws.join(format!("data/{n}.bin"));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, noise(n, 2 << 20)).unwrap();
        run_ok(&["snap"]);
    }
    let url = format!("ssh://tp@127.0.0.1:{port}/~/store");
    run_ok(&["remote", "add", "box", &url]);

    // One cut: the proxy closes the connection after 3 MiB upstream.
    toxiproxy_cli(
        &lab,
        &[
            "toxic",
            "add",
            "-t",
            "limit_data",
            "-u",
            "-n",
            "cut",
            "-a",
            "bytes=3145728",
            "ssh",
        ],
    );
    let cut = tidepack(&env, &ws, &["push"], &ssh);
    assert!(!cut.status.success(), "the cut push succeeded");
    toxiproxy_cli(&lab, &["toxic", "remove", "-n", "cut", "ssh"]);

    let resumed: serde_json::Value = serde_json::from_str(&run_ok(&["push", "--json"])).unwrap();
    assert_eq!(resumed["up_to_date"], false);
    assert!(
        resumed["bytes_sent"].as_u64().unwrap() < 6 << 20,
        "{resumed}"
    );
    let again: serde_json::Value = serde_json::from_str(&run_ok(&["push", "--json"])).unwrap();
    assert_eq!(again["up_to_date"], true);
}

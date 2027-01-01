//! Operator commands: install the systemd service, self-upgrade,
//! HomeKit pairing info, and the `remote` HTTP client.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use crate::config::{self, Config, Driver};
use crate::hap::state::{self as hap_state, HapState};
use crate::model::Request;
use crate::server::ADDR;

const BIN: &str = "/usr/local/bin/somfy";
/// The binary `upgrade` replaced, for its rollback.
const PREVIOUS_BIN: &str = "/usr/local/bin/.somfy.previous";
const UNIT_PATH: &str = "/etc/systemd/system/somfy.service";
const UNIT: &str = include_str!("../assets/somfy.service.tmpl");
const PIGPIOD_OVERRIDE_PATH: &str = "/etc/systemd/system/pigpiod.service.d/somfy-localhost.conf";
/// `-l`: pigpiod listens on loopback only. It has no authentication.
const PIGPIOD_OVERRIDE: &str = "[Service]\nExecStart=\nExecStart=/usr/bin/pigpiod -l\n";
const REPO: &str = "melkir/remote-gpio";

fn run(program: &str, args: &[&str]) -> Result<()> {
    let output = Command::new(program).args(args).output().with_context(|| format!("running {program}"))?;
    if !output.status.success() {
        bail!("{program} {} failed: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

fn require_root() -> Result<()> {
    if !nix::unistd::Uid::current().is_root() {
        bail!("must be run as root (use sudo)");
    }
    Ok(())
}

/// `chown` that changes a symlink itself rather than its target: the state
/// directory belongs to the service user, who could plant a link to a root file.
fn chown_nofollow(path: &Path, uid: nix::unistd::Uid, gid: nix::unistd::Gid) -> Result<()> {
    std::os::unix::fs::lchown(path, Some(uid.as_raw()), Some(gid.as_raw()))
        .with_context(|| format!("chown {}", path.display()))
}

/// Write `contents` unless the file already holds them; reports whether it wrote.
fn write_if_changed(path: &str, contents: &str) -> Result<bool> {
    if fs::read_to_string(path).is_ok_and(|old| old == contents) {
        return Ok(false);
    }
    config::write_atomic(Path::new(path), contents.as_bytes(), 0o644)?;
    Ok(true)
}

/// Apply the config to the host and (re)start the service. Idempotent: run it
/// again after editing the config.
/// The service user is `--user`, else the installed unit's (so re-running
/// under another admin's sudo never changes it), else the invoking sudo user.
pub fn install(config_path: &Path, config: &Config, user: Option<String>) -> Result<()> {
    require_root()?;
    let current_unit = fs::read_to_string(UNIT_PATH).unwrap_or_default();
    let user = user
        .or_else(|| current_unit.lines().find_map(|l| l.strip_prefix("User=")).map(str::to_owned))
        .or_else(|| std::env::var("SUDO_USER").ok().filter(|u| !u.is_empty() && u != "root"))
        .context("cannot tell which user should run the service; pass --user <name>")?;
    let account = nix::unistd::User::from_name(&user)?.with_context(|| format!("user {user} does not exist"))?;

    if !config_path.exists() {
        config::write_atomic(config_path, toml::to_string_pretty(config)?.as_bytes(), 0o644)?;
        println!("wrote default config to {}", config_path.display());
    }
    if config.driver == Driver::Rts {
        if !Path::new("/usr/bin/pigpiod").exists() {
            run("apt-get", &["update"])?;
            run("apt-get", &["install", "-y", "pigpio"]).context("installing pigpio")?;
        }
        if write_if_changed(PIGPIOD_OVERRIDE_PATH, PIGPIOD_OVERRIDE)? {
            run("systemctl", &["daemon-reload"])?;
        }
        run("systemctl", &["enable", "pigpiod"])?;
        run("systemctl", &["restart", "pigpiod"])?;
    }
    let unit = UNIT
        .replace("{{SERVICE_USER}}", &user)
        .replace("{{EXEC_START}}", &format!("{BIN} --config {} serve", config_path.display()))
        .replace("{{SPI_DEVICE}}", &config.rts.spi_device);
    if write_if_changed(UNIT_PATH, &unit)? {
        run("systemctl", &["daemon-reload"])?;
    }
    // Left behind by releases that let a `somfy` group restart the service.
    let _ = fs::remove_file("/etc/polkit-1/rules.d/50-somfy.rules");

    let state = Path::new(config::SYSTEM_STATE_DIR);
    fs::create_dir_all(state)?;
    fs::set_permissions(state, fs::Permissions::from_mode(0o700))?;
    for path in std::iter::once(state.to_path_buf()).chain(fs::read_dir(state)?.filter_map(|e| Some(e.ok()?.path()))) {
        chown_nofollow(&path, account.uid, account.gid)?;
    }
    run("systemctl", &["enable", "somfy"])?;
    run("systemctl", &["restart", "somfy"])?;
    println!("somfy installed as {user} and (re)started; logs: journalctl -u somfy -f");
    Ok(())
}

#[derive(serde::Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    body: String,
    assets: Vec<Asset>,
}

#[derive(serde::Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// Replace the binary with the latest stable (or nightly) release after
/// checking its SHA-256 and that it runs, then let the new binary's `install`
/// apply its own unit and restart. If the service does not become healthy, the
/// previous binary and its unit are put back.
pub async fn upgrade(config_path: &Path, nightly: bool) -> Result<()> {
    require_root()?;
    let client = reqwest::Client::builder().user_agent(concat!("somfy/", env!("CARGO_PKG_VERSION"))).build()?;
    let get = |url: &str| client.get(url).header("Accept", "application/vnd.github+json").send();
    let which = if nightly { "tags/nightly" } else { "latest" };
    let release: Release =
        get(&format!("https://api.github.com/repos/{REPO}/releases/{which}")).await?.error_for_status()?.json().await?;

    let up_to_date = if nightly {
        let commit = release.body.lines().find_map(|l| l.trim().strip_prefix("Commit:")).map(str::trim);
        commit.is_some_and(|sha| sha.eq_ignore_ascii_case(env!("VERGEN_GIT_SHA")))
    } else {
        release.tag_name == concat!("v", env!("CARGO_PKG_VERSION"))
    };
    if up_to_date {
        println!("already running {}", release.tag_name);
        return Ok(());
    }

    let asset = |name: &str| {
        release
            .assets
            .iter()
            .find(|a| a.name == name)
            .map(|a| a.browser_download_url.clone())
            .with_context(|| format!("release {} has no {name} asset", release.tag_name))
    };
    let sums = get(&asset("SHA256SUMS")?).await?.error_for_status()?.text().await?;
    let expected = sums
        .lines()
        .find_map(|line| {
            let (sha, file) = line.split_once(char::is_whitespace)?;
            (file.trim().trim_start_matches('*') == "somfy").then(|| sha.to_owned())
        })
        .context("SHA256SUMS has no entry for somfy")?;
    let binary = get(&asset("somfy")?).await?.error_for_status()?.bytes().await?;
    let actual = hex::encode(Sha256::digest(&binary));
    if !actual.eq_ignore_ascii_case(&expected) {
        bail!("checksum mismatch: expected {expected}, got {actual}");
    }

    let staged = Path::new("/usr/local/bin/.somfy.download");
    config::write_atomic(staged, &binary, 0o755)?;
    // The new binary must run and accept the current config before it replaces the old one.
    let smoke =
        Command::new(staged).args([OsStr::new("--config"), config_path.as_os_str(), OsStr::new("check")]).output()?;
    if !smoke.status.success() {
        let _ = fs::remove_file(staged);
        bail!("downloaded binary rejects this host or config: {}", String::from_utf8_lossy(&smoke.stderr).trim());
    }
    let config = config_path.to_str().context("config path is not UTF-8")?;
    let previous = Path::new(PREVIOUS_BIN);
    let replaced = Path::new(BIN).exists();
    if replaced {
        config::write_atomic(previous, &fs::read(BIN)?, 0o755).context("keeping the current binary")?;
    }
    fs::rename(staged, BIN)?;
    if let Err(e) = restart_into_installed(config).await {
        if !replaced {
            return Err(e.context("the new release failed, and there is no previous binary to restore"));
        }
        println!("{} failed ({e:#}); restoring the previous binary", release.tag_name);
        fs::rename(previous, BIN).context("restoring the previous binary")?;
        restart_into_installed(config).await.context("restored the previous binary, but it is not healthy either")?;
        return Err(e.context(format!("{} failed; the previous binary is running again", release.tag_name)));
    }
    println!("upgraded to {} ({})", release.tag_name, String::from_utf8_lossy(&smoke.stdout).trim());
    Ok(())
}

/// Apply the unit of the binary now at [`BIN`], restart into it, and wait for
/// it to answer. The wait outlasts the service's own wait for pigpiod.
async fn restart_into_installed(config: &str) -> Result<()> {
    run(BIN, &["--config", config, "install"])?;
    wait_healthy(&format!("http://{}:{}/health", ADDR.0, ADDR.1), Duration::from_secs(75)).await
}

async fn wait_healthy(url: &str, patience: Duration) -> Result<()> {
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5)).build()?;
    let deadline = Instant::now() + patience;
    loop {
        let result = client.get(url).send().await.and_then(reqwest::Response::error_for_status);
        match result {
            Ok(_) => return Ok(()),
            Err(e) if Instant::now() >= deadline => return Err(e).context("the service did not become healthy"),
            Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
        }
    }
}

/// Print the pairing code and QR, optionally after generating a new identity
/// (which drops every pairing).
pub fn homekit(config: &Config, reset: bool) -> Result<()> {
    let path = hap_state::path();
    let state = if reset {
        // The running server would save its old identity over the reset.
        let active = Command::new("systemctl").args(["is-active", "--quiet", "somfy"]).status();
        if active.is_ok_and(|s| s.success()) {
            bail!("stop the service first: sudo systemctl stop somfy");
        }
        let state = HapState::generate();
        state.save(&path)?;
        println!("HomeKit identity reset; start the service: sudo systemctl start somfy");
        state
    } else {
        HapState::load_or_init(&path)
            .with_context(|| format!("reading {} (run as the service user)", path.display()))?
    };
    // Under sudo, hand the file back to the state directory's owner (the service user).
    if let Some(dir) = path.parent().and_then(|d| fs::metadata(d).ok()) {
        use std::os::unix::fs::MetadataExt;
        if nix::unistd::Uid::current().is_root() {
            chown_nofollow(&path, dir.uid().into(), dir.gid().into())?;
        }
    }
    if !config.homekit {
        println!("HomeKit is off: set `homekit = true` in the config, then `sudo somfy install`");
    }
    println!("paired     : {} ({} controllers)", state.paired(), state.paired_controllers.len());
    println!("setup code : {}", state.display_code());
    println!("setup uri  : {}", state.setup_uri());
    if !state.paired() {
        println!("\n{}", hap_state::qr(&state.setup_uri())?);
    }
    Ok(())
}

#[derive(clap::Subcommand, Debug)]
pub enum Remote {
    #[command(flatten)]
    Send(Request),
    /// Print the selected channel
    Status,
    /// Print each selection change
    Watch,
}

pub async fn remote(command: Remote) -> Result<()> {
    let base = format!("http://{}:{}", ADDR.0, ADDR.1);
    let unreachable = || format!("cannot reach the somfy service at {base}");
    match command {
        Remote::Send(request) => {
            let response = reqwest::Client::new().post(format!("{base}/command")).json(&request).send().await;
            let response = response.with_context(unreachable)?;
            if !response.status().is_success() {
                bail!("HTTP {}: {}", response.status(), response.text().await.unwrap_or_default().trim());
            }
        }
        Remote::Status => {
            println!("{}", reqwest::get(format!("{base}/channel")).await.with_context(unreachable)?.text().await?);
        }
        Remote::Watch => {
            let mut response = reqwest::get(format!("{base}/events")).await.with_context(unreachable)?;
            let mut pending = String::new();
            while let Some(chunk) = response.chunk().await? {
                pending.push_str(&String::from_utf8_lossy(&chunk));
                while let Some((line, rest)) = pending.split_once('\n') {
                    if let Some(data) = line.trim_end().strip_prefix("data:") {
                        println!("{}", data.trim());
                    }
                    pending = rest.to_owned();
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Answers 503 to the first request and 200 to the second.
    #[tokio::test]
    async fn waits_until_the_service_is_healthy() {
        #[expect(deprecated, reason = "same provider as main")]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/health", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for status in ["503 Service Unavailable", "200 OK"] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.read(&mut [0; 1024]).await.unwrap();
                let reply = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        wait_healthy(&url, Duration::from_secs(10)).await.unwrap();
        server.await.unwrap();
        // Nothing listens there any more.
        assert!(wait_healthy(&url, Duration::ZERO).await.is_err());
    }
}

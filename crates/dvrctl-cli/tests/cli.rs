//! End-to-end tests of the `dvrctl` binary against the fake server.
//! Config goes to a temp dir and passwords to the file backend: the real keyring,
//! ~/.config/dvrctl and the real devices are never touched.

use dvrctl_testkit as common;

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use common::{FakeDahua, temp_dir};

fn dvrctl(config: &Path, args: &[&str], stdin: &str) -> Output {
    dvrctl_p2p(config, args, stdin, NO_CLOUD)
}

/// A P2P "cloud" that does not exist: every test sets one, so none can reach easy4ip.
const NO_CLOUD: &str = "127.0.0.1:1";

/// `dvrctl` with the P2P cloud at `cloud` (`host:port`).
fn base_cmd(config: &Path, cloud: &str) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_dvrctl"));
    c.env("DVRCTL_CONFIG_DIR", config)
        .env("DVRCTL_SECRET_BACKEND", "file")
        .env("DVRCTL_P2P_SERVER", cloud);
    c
}

fn dvrctl_p2p(config: &Path, args: &[&str], stdin: &str, cloud: &str) -> Output {
    let mut child = base_cmd(config, cloud)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

fn out(o: &Output) -> String {
    format!(
        "status={}\n--stdout--\n{}\n--stderr--\n{}",
        o.status,
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn add(config: &Path, fake: &FakeDahua, password: &str) -> Output {
    let port = fake.port.to_string();
    dvrctl(
        config,
        &["add", "127.0.0.1", "--user", "admin", "--name", "fake", "--port", &port, "--password-stdin"],
        &format!("{password}\n"),
    )
}

#[test]
fn add_saves_device_and_private_password() {
    let fake = FakeDahua::start("admin", "s3creta");
    let cfg = temp_dir("cli-add");
    let o = add(&cfg, &fake, "s3creta");
    assert!(o.status.success(), "{}", out(&o));
    assert!(String::from_utf8_lossy(&o.stdout).contains("4 canales"), "{}", out(&o));
    // Fallback must be announced.
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(stderr.contains("AVISO") && stderr.contains("600"), "{}", out(&o));

    let devices = std::fs::read_to_string(cfg.join("devices.toml")).unwrap();
    assert!(devices.contains("channels = 4"), "{devices}");
    assert!(!devices.contains("s3creta"), "password leaked into devices.toml");

    let cred = cfg.join("credentials.toml");
    assert_eq!(std::fs::metadata(&cred).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(std::fs::read_to_string(&cred).unwrap().contains("s3creta"));
}

#[test]
fn add_with_wrong_password_saves_nothing() {
    let fake = FakeDahua::start("admin", "s3creta");
    let cfg = temp_dir("cli-add-bad");
    let o = add(&cfg, &fake, "mala");
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("incorrectos"), "{}", out(&o));
    assert!(!cfg.join("devices.toml").exists());
    assert!(!cfg.join("credentials.toml").exists());
}

#[test]
fn urls_lists_every_channel() {
    let fake = FakeDahua::start("admin", "p@ss");
    let cfg = temp_dir("cli-urls");
    assert!(add(&cfg, &fake, "p@ss").status.success());
    let o = dvrctl(&cfg, &["urls", "--sub"], "");
    assert!(o.status.success(), "{}", out(&o));
    let stdout = String::from_utf8_lossy(&o.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 4, "{stdout}");
    assert_eq!(lines[0], "rtsp://admin:p%40ss@127.0.0.1:554/cam/realmonitor?channel=1&subtype=1");
    assert!(lines[3].contains("channel=4&subtype=1"));
}

#[test]
fn set_ip_without_yes_changes_nothing() {
    let fake = FakeDahua::start("admin", "x");
    let cfg = temp_dir("cli-setip-dry");
    assert!(add(&cfg, &fake, "x").status.success());
    let o = dvrctl(
        &cfg,
        &["set-ip", "fake", "--new-ip", "127.0.0.2", "--gateway", "127.0.0.254", "--skip-conflict-check"],
        "",
    );
    assert!(o.status.success(), "{}", out(&o));
    assert!(String::from_utf8_lossy(&o.stdout).contains("Simulación"), "{}", out(&o));
    assert!(fake.set_config_calls().is_empty(), "dry-run sent setConfig!");
    let devices = std::fs::read_to_string(cfg.join("devices.toml")).unwrap();
    assert!(devices.contains("host = \"127.0.0.1\""));
}

#[test]
fn set_ip_with_yes_applies_and_updates_config() {
    let fake = FakeDahua::start("admin", "x");
    let cfg = temp_dir("cli-setip-yes");
    assert!(add(&cfg, &fake, "x").status.success());
    let o = dvrctl(
        &cfg,
        &[
            "set-ip", "fake", "--new-ip", "127.0.0.2", "--gateway", "127.0.0.254",
            "--skip-conflict-check", "--wait", "0", "--yes",
        ],
        "",
    );
    assert!(o.status.success(), "{}", out(&o));
    let calls = fake.set_config_calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].contains("Network.eth0.IPAddress=127.0.0.2"));
    assert!(calls[0].contains("Network.eth0.DhcpEnable=false"));
    let devices = std::fs::read_to_string(cfg.join("devices.toml")).unwrap();
    assert!(devices.contains("host = \"127.0.0.2\""), "{devices}");
}

#[test]
fn set_ip_rejects_gateway_outside_subnet() {
    let fake = FakeDahua::start("admin", "x");
    let cfg = temp_dir("cli-setip-gw");
    assert!(add(&cfg, &fake, "x").status.success());
    let o = dvrctl(
        &cfg,
        &[
            "set-ip", "fake", "--new-ip", "127.0.0.2", "--gateway", "10.0.0.1", "--mask", "255.255.255.0",
            "--skip-conflict-check", "--wait", "0", "--yes",
        ],
        "",
    );
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("gateway"), "{}", out(&o));
    assert!(fake.set_config_calls().is_empty());
}

#[test]
fn remove_deletes_device_and_password() {
    let fake = FakeDahua::start("admin", "x");
    let cfg = temp_dir("cli-remove");
    assert!(add(&cfg, &fake, "x").status.success());
    let o = dvrctl(&cfg, &["remove", "fake"], "");
    assert!(o.status.success(), "{}", out(&o));
    let cred = std::fs::read_to_string(cfg.join("credentials.toml")).unwrap();
    assert!(!cred.contains("fake"), "{cred}");
    let o = dvrctl(&cfg, &["urls"], "");
    assert!(!o.status.success());
}

#[test]
fn go2rtc_writes_private_yaml_and_backs_up() {
    let fake = FakeDahua::start("admin", "s3creta");
    let cfg = temp_dir("cli-go2rtc");
    assert!(add(&cfg, &fake, "s3creta").status.success());
    let yaml = cfg.join("go2rtc").join("go2rtc.yaml");
    let yaml_s = yaml.to_str().unwrap();

    let o = dvrctl(&cfg, &["go2rtc", "--out", yaml_s], "");
    assert!(o.status.success(), "{}", out(&o));
    let text = std::fs::read_to_string(&yaml).unwrap();
    assert!(text.contains("'fake_ch1': 'rtsp://admin:s3creta@127.0.0.1:554/cam/realmonitor?channel=1&subtype=0'"), "{text}");
    assert!(text.contains("'fake_ch4_sub':"));
    assert_eq!(std::fs::metadata(&yaml).unwrap().permissions().mode() & 0o777, 0o600);
    let stdout = String::from_utf8_lossy(&o.stdout);
    assert!(stdout.contains(
        "http://localhost:1984/stream.html?src=fake_ch1_sub&src=fake_ch2_sub&src=fake_ch3_sub&src=fake_ch4_sub"
    ), "{stdout}");
    assert!(stdout.contains("docker restart"));
    // The password must never be printed.
    assert!(!out(&o).contains("s3creta"));

    // Same contents again: nothing to do, no backup.
    let o = dvrctl(&cfg, &["go2rtc", "--out", yaml_s], "");
    assert!(o.status.success(), "{}", out(&o));
    assert!(!cfg.join("go2rtc").join("go2rtc.yaml.bak").exists());

    // Different contents, no terminal, no --force: refuse and keep the file.
    std::fs::write(&yaml, "a mano\n").unwrap();
    let o = dvrctl(&cfg, &["go2rtc", "--out", yaml_s], "");
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("--force"), "{}", out(&o));
    assert_eq!(std::fs::read_to_string(&yaml).unwrap(), "a mano\n");

    // --force: overwrite and keep a private .bak.
    let o = dvrctl(&cfg, &["go2rtc", "--out", yaml_s, "--force"], "");
    assert!(o.status.success(), "{}", out(&o));
    let bak = cfg.join("go2rtc").join("go2rtc.yaml.bak");
    assert_eq!(std::fs::read_to_string(&bak).unwrap(), "a mano\n");
    assert_eq!(std::fs::metadata(&bak).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(std::fs::read_to_string(&yaml).unwrap().contains("'fake_ch1'"));
}

#[test]
fn go2rtc_without_devices_fails_helpfully() {
    let cfg = temp_dir("cli-go2rtc-empty");
    let o = dvrctl(&cfg, &["go2rtc", "--out", cfg.join("x.yaml").to_str().unwrap()], "");
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("dvrctl add"), "{}", out(&o));
}

#[test]
fn scan_merges_onvif_with_port_scan() {
    // Only 127.0.0.1: the port scan and the ONVIF probe stay on loopback.
    let onvif = common::FakeOnvif::start("DH-XVR-FAKE");
    let cfg = temp_dir("cli-scan");
    let target = onvif.addr.to_string();
    let o = dvrctl(&cfg, &["scan", "127.0.0.1/32", "--onvif-wait", "400", "--onvif-target", &target], "");
    assert!(o.status.success(), "{}", out(&o));
    let stdout = String::from_utf8_lossy(&o.stdout);
    let rows: Vec<&str> = stdout.lines().filter(|l| l.starts_with("127.0.0.1")).collect();
    assert_eq!(rows.len(), 1, "{stdout}");
    assert!(rows[0].contains("DH-XVR-FAKE"), "{stdout}");
}

#[test]
fn scan_survives_onvif_failure() {
    let cfg = temp_dir("cli-scan-fail");
    let o = dvrctl(&cfg, &["scan", "127.0.0.1/32", "--onvif-wait", "200", "--onvif-target", "127.0.0.1:0"], "");
    assert!(o.status.success(), "{}", out(&o));
    assert!(String::from_utf8_lossy(&o.stderr).contains("ONVIF no funcionó"), "{}", out(&o));
}

// ---------------------------------------------------------------- tunnel (P2P, fake cloud)

#[test]
fn tunnel_relays_rtsp_through_fake_cloud() {
    use std::io::{BufRead, BufReader, Read};
    let fake = common::FakeP2p::start(common::P2pBehavior::default());
    let cfg = temp_dir("cli-tunnel");
    let mut child = base_cmd(&cfg, &fake.server)
        .args(["tunnel", common::p2p::SERIAL, "--relay"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut seen = Vec::new();
    let mut port = None;
    for line in lines.by_ref().take(8) {
        let line = line.unwrap();
        if let Some(rest) = line.trim_start().strip_prefix("RTSP  127.0.0.1:") {
            port = rest.split_whitespace().next().and_then(|p| p.parse::<u16>().ok());
        }
        let done = line.starts_with("Ctrl+C");
        seen.push(line);
        if done {
            break;
        }
    }
    let Some(port) = port else {
        let _ = child.kill();
        panic!("no RTSP port in output: {seen:#?}");
    };
    let text = seen.join("\n");
    assert!(text.contains("(relay)") && text.contains("Solo escucha en 127.0.0.1"), "{text}");
    assert!(text.contains("-rtsp_transport tcp") && text.contains("admin:CLAVE@"), "{text}");

    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(3))).unwrap();
    s.write_all(b"OPTIONS * RTSP/1.0\r\n\r\n").unwrap();
    let mut buf = [0u8; 64];
    let n = s.read(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"554:OPTIONS * RTSP/1.0\r\n\r\n");
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn tunnel_rejects_bad_serial() {
    let cfg = temp_dir("cli-tunnel-bad");
    let o = dvrctl(&cfg, &["tunnel", "no/vale"], "");
    assert!(!o.status.success(), "{}", out(&o));
    assert!(String::from_utf8_lossy(&o.stderr).contains("número de serie"), "{}", out(&o));
}

// ---------------------------------------------------------------- 4b: serial, connect, add-p2p

use common::p2p::SERIAL;

/// Spawns a long-running dvrctl and collects stdout lines until `done` matches one
/// (or 12 lines). The child is returned so the caller can kill it.
fn spawn_until(
    cfg: &Path,
    cloud: &str,
    args: &[&str],
    done: impl Fn(&str) -> bool,
) -> (std::process::Child, Vec<String>) {
    use std::io::{BufRead, BufReader};
    let mut child = base_cmd(cfg, cloud).args(args).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut seen = Vec::new();
    for line in BufReader::new(child.stdout.take().unwrap()).lines().take(12) {
        let line = line.unwrap();
        let stop = done(&line);
        seen.push(line);
        if stop {
            break;
        }
    }
    (child, seen)
}

/// A port with nothing listening.
fn closed_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

#[test]
fn add_reads_and_saves_serial() {
    let fake = FakeDahua::start("admin", "s3creta");
    let cfg = temp_dir("cli-add-sn");
    let o = add(&cfg, &fake, "s3creta");
    assert!(o.status.success(), "{}", out(&o));
    let stdout = String::from_utf8_lossy(&o.stdout);
    assert!(stdout.contains(&format!("Número de serie {SERIAL}")) && stdout.contains("«auto»"), "{}", out(&o));
    let toml = std::fs::read_to_string(cfg.join("devices.toml")).unwrap();
    assert!(toml.contains(&format!("serial = \"{SERIAL}\"")), "{toml}");
    assert!(!toml.contains("connect"), "unset connect is not written: {toml}");

    let l = dvrctl(&cfg, &["list"], "");
    let list = String::from_utf8_lossy(&l.stdout);
    assert!(list.contains(SERIAL) && list.contains("auto"), "{list}");
}

#[test]
fn add_p2p_probes_through_tunnel_and_saves() {
    let dahua = FakeDahua::start("admin", "s3creta");
    let cloud = common::FakeP2p::start(common::P2pBehavior { forward: vec![(80, dahua.port)], ..Default::default() });
    let cfg = temp_dir("cli-add-p2p");
    let o = dvrctl_p2p(&cfg, &["add-p2p", SERIAL, "--user", "admin", "--password-stdin"], "s3creta\n", &cloud.server);
    assert!(o.status.success(), "{}", out(&o));
    assert!(String::from_utf8_lossy(&o.stdout).contains("4 canales"), "{}", out(&o));

    let toml = std::fs::read_to_string(cfg.join("devices.toml")).unwrap();
    assert!(toml.contains("name = \"dvr-0001\""), "{toml}");
    assert!(toml.contains("connect = \"p2p\"") && toml.contains(&format!("serial = \"{SERIAL}\"")), "{toml}");
    assert!(toml.contains("host = \"\""), "{toml}");
    assert!(!toml.contains("s3creta"), "{toml}");
    let creds = std::fs::read_to_string(cfg.join("credentials.toml")).unwrap();
    assert!(creds.contains("s3creta"));

    // Same SN under another name is refused.
    let o = dvrctl_p2p(&cfg, &["add-p2p", SERIAL, "--name", "otro", "--password-stdin"], "s3creta\n", &cloud.server);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("dvr-0001"), "{}", out(&o));
}

#[test]
fn add_p2p_wrong_password_saves_nothing() {
    let dahua = FakeDahua::start("admin", "s3creta");
    let cloud = common::FakeP2p::start(common::P2pBehavior { forward: vec![(80, dahua.port)], ..Default::default() });
    let cfg = temp_dir("cli-add-p2p-bad");
    let o = dvrctl_p2p(&cfg, &["add-p2p", SERIAL, "--password-stdin"], "mala\n", &cloud.server);
    assert!(!o.status.success(), "{}", out(&o));
    assert!(String::from_utf8_lossy(&o.stderr).contains("usuario o clave incorrectos"), "{}", out(&o));
    assert!(!cfg.join("devices.toml").exists());
}

fn write_devices(cfg: &Path, toml: &str) {
    std::fs::write(cfg.join("devices.toml"), toml).unwrap();
    // File backend in the temp dir: never the real keyring.
    let secrets = dvrctl_core::secrets::Secrets::file_only(cfg);
    for name in ["remoto", "casa"] {
        secrets.set(name, "s3creta").unwrap();
    }
}

#[test]
fn urls_of_p2p_device_point_to_the_tunnel_and_keep_it_open() {
    let cloud = common::FakeP2p::start(common::P2pBehavior::default());
    let cfg = temp_dir("cli-urls-p2p");
    write_devices(
        &cfg,
        &format!("[[device]]\nname = \"remoto\"\nuser = \"admin\"\nchannels = 2\nserial = \"{SERIAL}\"\nconnect = \"p2p\"\n"),
    );
    let (mut child, lines) = spawn_until(&cfg, &cloud.server, &["urls", "--sub"], |l| l.contains("channel=2"));
    let text = lines.join("\n");
    let first = lines.first().cloned().unwrap_or_default();
    assert!(first.starts_with("rtsp://admin:s3creta@127.0.0.1:"), "{text}");
    // The process is still holding the tunnel: the RTSP port answers (fake echo).
    let port: u16 = first["rtsp://admin:s3creta@127.0.0.1:".len()..].split('/').next().unwrap().parse().unwrap();
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(3))).unwrap();
    s.write_all(b"OPTIONS").unwrap();
    let mut buf = [0u8; 32];
    use std::io::Read;
    let n = s.read(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"554:OPTIONS");
    assert!(child.try_wait().unwrap().is_none(), "urls must stay open while tunnels are in use");
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn urls_auto_uses_host_when_reachable_and_exits() {
    let dahua = FakeDahua::start("admin", "s3creta");
    let cfg = temp_dir("cli-urls-auto");
    write_devices(
        &cfg,
        &format!(
            "[[device]]\nname = \"casa\"\nhost = \"127.0.0.1\"\nuser = \"admin\"\nchannels = 1\n\
             http_port = {}\nserial = \"{SERIAL}\"\n",
            dahua.port
        ),
    );
    let o = dvrctl(&cfg, &["urls", "--main"], "");
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "rtsp://admin:s3creta@127.0.0.1:554/cam/realmonitor?channel=1&subtype=0");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("conectado por local") && err.contains("número de serie coincide"), "{err}");
}

#[test]
fn urls_auto_with_another_device_at_the_ip_goes_p2p_without_sending_the_password() {
    let stranger = FakeDahua::with(
        "admin",
        "s3creta",
        common::Behavior { realm: "Login to OTROSN999".into(), ..Default::default() },
    );
    let cloud = common::FakeP2p::start(common::P2pBehavior::default());
    let cfg = temp_dir("cli-urls-other-sn");
    write_devices(
        &cfg,
        &format!(
            "[[device]]\nname = \"casa\"\nhost = \"127.0.0.1\"\nuser = \"admin\"\nchannels = 1\n\
             http_port = {}\nserial = \"{SERIAL}\"\n",
            stranger.port
        ),
    );
    let mut child = base_cmd(&cfg, &cloud.server)
        .args(["urls", "--main"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::{BufRead, BufReader};
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut said = String::new();
    while stderr.read_line(&mut said).unwrap_or(0) > 0 && !said.contains("conectado por") {}
    let _ = child.kill();
    let _ = child.wait();
    assert!(said.contains("SN distinto") && said.contains("OTROSN999") && said.contains("P2P"), "{said}");
    assert!(stranger.requests().iter().all(|r| !r.had_auth), "the other device got credentials");
}

#[test]
fn urls_auto_falls_back_to_p2p_when_host_is_down() {
    let cloud = common::FakeP2p::start(common::P2pBehavior::default());
    let cfg = temp_dir("cli-urls-auto-p2p");
    write_devices(
        &cfg,
        &format!(
            "[[device]]\nname = \"casa\"\nhost = \"127.0.0.1\"\nuser = \"admin\"\nchannels = 1\n\
             http_port = {}\nrtsp_port = 554\nserial = \"{SERIAL}\"\n",
            closed_port()
        ),
    );
    let (mut child, lines) = spawn_until(&cfg, &cloud.server, &["urls", "--main"], |l| l.contains("channel=1"));
    let _ = child.kill();
    let _ = child.wait();
    let line = lines.join("\n");
    assert!(line.starts_with("rtsp://admin:s3creta@127.0.0.1:") && !line.contains(":554/"), "{line}");
}

#[test]
fn tunnel_accepts_a_saved_device_name() {
    let cloud = common::FakeP2p::start(common::P2pBehavior::default());
    let cfg = temp_dir("cli-tunnel-name");
    write_devices(
        &cfg,
        &format!("[[device]]\nname = \"remoto\"\nuser = \"jefe\"\nchannels = 4\nserial = \"{SERIAL}\"\n"),
    );
    let (mut child, lines) = spawn_until(&cfg, &cloud.server, &["tunnel", "remoto"], |l| l.starts_with("Ctrl+C"));
    let _ = child.kill();
    let _ = child.wait();
    let text = lines.join("\n");
    assert!(text.contains(&format!("Túnel P2P abierto con {SERIAL}")) && text.contains("jefe:CLAVE@"), "{text}");
}

#[test]
fn p2p_only_device_is_skipped_by_go2rtc_and_refused_by_set_ip() {
    let cfg = temp_dir("cli-p2p-only");
    write_devices(
        &cfg,
        &format!("[[device]]\nname = \"remoto\"\nuser = \"admin\"\nchannels = 4\nserial = \"{SERIAL}\"\n"),
    );
    let o = dvrctl(&cfg, &["go2rtc", "--out", cfg.join("g.yaml").to_str().unwrap()], "");
    assert!(!o.status.success(), "{}", out(&o));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("solo es accesible por P2P") && err.contains("tunnel remoto"), "{}", out(&o));

    let o = dvrctl(&cfg, &["set-ip", "remoto", "--new-ip", "10.0.0.9", "--gateway", "10.0.0.1"], "");
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("solo funciona en la red local"), "{}", out(&o));
}

fn streams_setup(tag: &str, http_password: &str) -> (std::path::PathBuf, FakeDahua, common::FakeRtsp) {
    let http = FakeDahua::start("admin", http_password);
    let rtsp = common::FakeRtsp::start(
        "admin",
        "s3creta",
        common::rtsp::RtspBehavior { audio: vec![(3, 0, "PCMA/8000".into())], channels: 4 },
    );
    let cfg = temp_dir(tag);
    write_devices(
        &cfg,
        &format!(
            "[[device]]\nname = \"casa\"\nhost = \"127.0.0.1\"\nuser = \"admin\"\nchannels = 4\n\
             http_port = {}\nrtsp_port = {}\n",
            http.port, rtsp.port
        ),
    );
    (cfg, http, rtsp)
}

#[test]
fn streams_finds_the_channel_with_audio_and_warns_it_is_main_only() {
    let (cfg, _http, rtsp) = streams_setup("cli-streams", "s3creta");
    let o = dvrctl(&cfg, &["streams", "casa"], "");
    assert!(o.status.success(), "{}", out(&o));
    let text = String::from_utf8_lossy(&o.stdout);
    let row3 = text.lines().find(|l| l.starts_with("3 ")).unwrap_or_default();
    assert!(row3.contains("CAM 3") && row3.contains("H.264 + audio G.711 A-law 8 kHz"), "{text}");
    assert!(row3.ends_with("H.264, sin audio"), "{text}");
    assert!(text.lines().find(|l| l.starts_with("1 ")).is_some_and(|l| !l.contains("audio G")), "{text}");
    assert!(text.contains("audio solo en el principal (HD): casa canal 3"), "{text}");
    assert_eq!(rtsp.failed_logins(), 0);
    assert_eq!(rtsp.second_describes(), 0, "Dahua answers one DESCRIBE per connection");
    // Read-only: nothing but DESCRIBE.
    assert!(rtsp.requests().iter().all(|r| r.target.starts_with("rtsp://127.0.0.1:")));
}

#[test]
fn streams_with_wrong_password_stops_at_the_first_failure() {
    let (cfg, http, rtsp) = streams_setup("cli-streams-badpw", "otra");
    let o = dvrctl(&cfg, &["streams", "casa"], "");
    assert!(!o.status.success(), "{}", out(&o));
    assert!(String::from_utf8_lossy(&o.stderr).contains("usuario o clave incorrectos"), "{}", out(&o));
    assert_eq!(http.requests().iter().filter(|r| r.had_auth && !r.authorized).count(), 1);
    assert!(rtsp.requests().is_empty(), "no RTSP login after a failed one");
}

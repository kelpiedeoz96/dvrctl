mod view;

use std::io::{BufRead, IsTerminal, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};

use dvrctl_core::config::{self, Config, Connect, Device};
use dvrctl_core::dahua::{ApiError, Client};
use dvrctl_core::go2rtc::{self, WriteOutcome};
use dvrctl_core::net::{self, Cidr};
use dvrctl_core::endpoint::{self, Endpoint, Via};
use dvrctl_core::{discover, onvif, p2p, probe};
use dvrctl_core::rtsp::{self, Stream};
use dvrctl_core::secrets::{Location, Secrets};
use view::Tile;

#[derive(Parser)]
#[command(
    name = "dvrctl",
    version,
    about = "Gestiona DVR/NVR Dahua desde Linux (reemplazo ligero de SmartPSS/ConfigTool)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args)]
struct PasswordArgs {
    /// Lee la clave de la entrada estándar (una línea) en vez de pedirla
    #[arg(long)]
    password_stdin: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Escanea la red buscando equipos (puertos 554 y 37777 + ONVIF WS-Discovery)
    Scan {
        /// Red en formato CIDR, p. ej. 192.168.1.0/24 (por defecto, la tuya)
        red: Option<String>,
        /// Timeout por conexión, en milisegundos
        #[arg(long, default_value_t = 400)]
        timeout: u64,
        /// Conexiones simultáneas
        #[arg(long, default_value_t = 256)]
        concurrency: usize,
        /// No usar descubrimiento ONVIF (solo escaneo de puertos)
        #[arg(long)]
        no_onvif: bool,
        /// Cuánto esperar respuestas ONVIF, en milisegundos
        #[arg(long, default_value_t = 2000)]
        onvif_wait: u64,
        /// Destino del Probe ONVIF (solo para tests)
        #[arg(long, hide = true, default_value_t = SocketAddr::V4(onvif::MULTICAST))]
        onvif_target: SocketAddr,
    },
    /// Genera el go2rtc.yaml con todos los equipos guardados
    Go2rtc {
        /// Ruta del archivo (por defecto ~/go2rtc/go2rtc.yaml)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Sobrescribe sin preguntar (siempre deja copia .bak)
        #[arg(long)]
        force: bool,
        /// URL base de la interfaz web de go2rtc
        #[arg(long, default_value = go2rtc::DEFAULT_WEB)]
        web: String,
    },
    /// Añade (o actualiza) un equipo: guarda la clave en el keyring y detecta los canales
    Add {
        /// IP o nombre de host del equipo
        host: String,
        #[arg(long, default_value = "admin")]
        user: String,
        /// Nombre corto para referirte al equipo (por defecto dvr-<último octeto>)
        #[arg(long)]
        name: Option<String>,
        /// Puerto HTTP
        #[arg(long, default_value_t = 80)]
        port: u16,
        #[arg(long, default_value_t = 554)]
        rtsp_port: u16,
        /// Número de canales (si la detección automática falla)
        #[arg(long)]
        channels: Option<u32>,
        /// Cómo conectarse: auto (IP si responde, si no P2P), local o p2p
        #[arg(long)]
        connect: Option<Connect>,
        #[command(flatten)]
        pw: PasswordArgs,
    },
    /// Añade (o actualiza) un equipo por su número de serie, por P2P (sin IP ni puertos abiertos)
    AddP2p {
        /// Número de serie (etiqueta del equipo o menú Sistema → Información)
        serial: String,
        #[arg(long, default_value = "admin")]
        user: String,
        /// Nombre corto (por defecto dvr-<4 últimos caracteres del SN>)
        #[arg(long)]
        name: Option<String>,
        /// IP o dominio en la red local, si lo sabes (entonces la conexión es «auto»)
        #[arg(long)]
        host: Option<String>,
        /// Número de canales (si la detección automática falla)
        #[arg(long)]
        channels: Option<u32>,
        /// Solo por relay (desde la misma red que el equipo el directo no funciona)
        #[arg(long)]
        relay: bool,
        #[command(flatten)]
        pw: PasswordArgs,
    },
    /// Lista los equipos guardados
    List,
    /// Quita un equipo guardado y su clave
    Remove { dispositivo: String },
    /// Pone una IP fija. Sin --yes solo muestra lo que haría
    SetIp {
        /// Nombre o IP del equipo (guardado o no)
        dispositivo: String,
        #[arg(long)]
        new_ip: Ipv4Addr,
        #[arg(long)]
        gateway: Ipv4Addr,
        /// Máscara (por defecto, la que tiene ahora)
        #[arg(long)]
        mask: Option<Ipv4Addr>,
        /// Aplica el cambio de verdad
        #[arg(long)]
        yes: bool,
        /// Segundos a esperar a que responda en la IP nueva (0 = no esperar)
        #[arg(long, default_value_t = 90)]
        wait: u64,
        /// No comprobar si la IP nueva ya está en uso
        #[arg(long)]
        skip_conflict_check: bool,
        /// Usuario (solo para equipos no guardados)
        #[arg(long)]
        user: Option<String>,
        /// Puerto HTTP (solo para equipos no guardados)
        #[arg(long)]
        port: Option<u16>,
        #[command(flatten)]
        pw: PasswordArgs,
    },
    /// Imprime las URLs RTSP de los canales (¡incluyen la clave!)
    Urls {
        /// Nombre o IP del equipo (por defecto, todos)
        dispositivo: Option<String>,
        /// Solo el stream principal, una URL por línea
        #[arg(long, conflicts_with = "sub")]
        main: bool,
        /// Solo el substream, una URL por línea
        #[arg(long)]
        sub: bool,
    },
    /// Abre un túnel P2P por número de serie (como SmartPSS): HTTP y RTSP del equipo en 127.0.0.1
    Tunnel {
        /// Equipo guardado (nombre/IP/SN) o un número de serie
        dispositivo: String,
        /// Solo por relay (lo que funciona estando en la misma red que el equipo)
        #[arg(long, conflicts_with = "direct")]
        relay: bool,
        /// Solo conexión directa, sin caer a relay
        #[arg(long)]
        direct: bool,
        /// Puerto local para RTSP (0 = uno libre)
        #[arg(long, default_value_t = 0)]
        rtsp_port: u16,
        /// Puerto local para HTTP (0 = uno libre)
        #[arg(long, default_value_t = 0)]
        http_port: u16,
        /// Usuario para la URL de ejemplo (si no es un equipo guardado)
        #[arg(long, default_value = "admin")]
        user: String,
    },
    /// Abre los canales en mpv (substream, en cuadrícula)
    View {
        /// Nombre o IP del equipo (por defecto, todos)
        dispositivo: Option<String>,
        /// Usa el stream principal en vez del substream
        #[arg(long)]
        main: bool,
        /// Una ventana por canal en vez de cuadrícula
        #[arg(long)]
        separate: bool,
        /// Solo este canal
        #[arg(long)]
        channel: Option<u32>,
        /// Con sonido (por defecto mpv abre silenciado; con `m` se activa). En cuadrícula
        /// mezcla los canales que traen audio
        #[arg(long)]
        audio: bool,
    },
    /// Qué lleva cada canal: códec de video y si trae audio, en el principal y en el substream
    /// (solo lectura: no cambia nada en el equipo)
    Streams {
        /// Nombre o IP del equipo (por defecto, todos)
        dispositivo: Option<String>,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    if let Err(e) = run(cli).await {
        eprintln!("error: {e}");
        for cause in e.chain().skip(1) {
            eprintln!("  causa: {cause}");
        }
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<()> {
    let dir = config::config_dir()?;
    match cli.cmd {
        Cmd::Scan { red, timeout, concurrency, no_onvif, onvif_wait, onvif_target } => {
            let onvif = (!no_onvif).then_some((onvif_target, Duration::from_millis(onvif_wait)));
            cmd_scan(&dir, red, timeout, concurrency, onvif).await
        }
        Cmd::Go2rtc { out, force, web } => cmd_go2rtc(&dir, out, force, &web),
        Cmd::Add { host, user, name, port, rtsp_port, channels, connect, pw } => {
            let req = AddRequest { host, user, name, port, rtsp_port, channels, connect };
            cmd_add(&dir, req, pw.password_stdin).await
        }
        Cmd::AddP2p { serial, user, name, host, channels, relay, pw } => {
            let mode = if relay { p2p::Mode::Relay } else { p2p::Mode::Auto };
            let opts = p2p::TunnelOpts { mode, ..p2p::TunnelOpts::default() };
            cmd_add_p2p(&dir, &serial, user, name, host, channels, &opts, pw.password_stdin).await
        }
        Cmd::List => cmd_list(&dir),
        Cmd::Remove { dispositivo } => cmd_remove(&dir, &dispositivo),
        Cmd::SetIp {
            dispositivo,
            new_ip,
            gateway,
            mask,
            yes,
            wait,
            skip_conflict_check,
            user,
            port,
            pw,
        } => {
            let req = SetIpRequest { new_ip, gateway, mask, yes, wait, skip_conflict_check };
            cmd_set_ip(&dir, &dispositivo, req, user, port, pw.password_stdin).await
        }
        Cmd::Urls { dispositivo, main, sub } => {
            let only = if main { Some(Stream::Main) } else if sub { Some(Stream::Sub) } else { None };
            cmd_urls(&dir, dispositivo.as_deref(), only).await
        }
        Cmd::Tunnel { dispositivo, relay, direct, rtsp_port, http_port, user } => {
            let mode = if relay { p2p::Mode::Relay } else if direct { p2p::Mode::Direct } else { p2p::Mode::Auto };
            let opts = p2p::TunnelOpts { mode, rtsp_port, http_port, ..p2p::TunnelOpts::default() };
            cmd_tunnel(&dir, &dispositivo, opts, &user).await
        }
        Cmd::View { dispositivo, main, separate, channel, audio } => {
            let stream = if main { Stream::Main } else { Stream::Sub };
            cmd_view(&dir, dispositivo.as_deref(), stream, separate, channel, audio).await
        }
        Cmd::Streams { dispositivo } => cmd_streams(&dir, dispositivo.as_deref()).await,
    }
}

// ---------------------------------------------------------------- helpers

fn read_password(prompt: &str, from_stdin: bool) -> Result<String> {
    let pw = if from_stdin {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line).context("no pude leer la clave de stdin")?;
        line.trim_end_matches(['\n', '\r']).to_string()
    } else {
        rpassword::prompt_password(prompt)
            .context("no pude leer la clave desde la terminal; si no hay terminal usa --password-stdin")?
    };
    if pw.is_empty() {
        bail!("la clave está vacía");
    }
    Ok(pw)
}

fn warn_stored(loc: &Location) {
    if let Location::File { path, reason } = loc {
        eprintln!("⚠ AVISO: no se pudo usar el keyring del sistema ({reason}).");
        eprintln!("  La clave se guardó en {} con permisos 600.", path.display());
        eprintln!("  Instala/arranca un Secret Service (gnome-keyring o KWallet) y vuelve a ejecutar");
        eprintln!("  `dvrctl add` para moverla al keyring.");
    }
}

fn warn_read(loc: &Location) {
    if let Location::File { path, reason } = loc {
        eprintln!("aviso: clave leída de {} (sin keyring: {reason})", path.display());
    }
}

fn get_password(secrets: &Secrets, device: &Device) -> Result<String> {
    let (pw, loc) = secrets.get(&device.name)?;
    warn_read(&loc);
    Ok(pw)
}

fn yes_no(b: bool) -> &'static str {
    if b { "sí" } else { "no" }
}

// ---------------------------------------------------------------- scan

async fn cmd_scan(
    dir: &Path,
    red: Option<String>,
    timeout_ms: u64,
    concurrency: usize,
    onvif_opts: Option<(SocketAddr, Duration)>,
) -> Result<()> {
    let (cidr, iface) = match red {
        Some(r) => (r.parse::<Cidr>()?, None),
        None => {
            let (c, iface) = net::detect_local_subnet()?;
            (c, Some(iface))
        }
    };
    let n = cidr.host_count();
    if n > net::MAX_HOSTS {
        bail!(
            "{cidr} tiene {n} direcciones; el máximo es {}. Usa una red más pequeña, p. ej. /24",
            net::MAX_HOSTS
        );
    }
    let via = iface.map(|i| format!(", interfaz {i}")).unwrap_or_default();
    let method = if onvif_opts.is_some() { " + ONVIF" } else { "" };
    eprintln!("Escaneando {cidr} ({n} hosts{via}) en los puertos 554 y 37777{method}…");

    let start = Instant::now();
    let opts = discover::ScanOptions {
        timeout: Duration::from_millis(timeout_ms),
        concurrency,
        onvif: onvif_opts,
    };
    let report = discover::scan(cidr, &opts).await?;
    if let discover::OnvifOutcome::Failed(e) = &report.onvif {
        eprintln!("aviso: el descubrimiento ONVIF no funcionó ({e}); sigo solo con el escaneo de puertos.");
    }
    let cfg = Config::load(dir).unwrap_or_default();

    if report.hosts.is_empty() {
        println!("No encontré equipos en {cidr} (puertos 554/37777{method}).");
    } else {
        println!(
            "{:<16} {:<18} {:<4} {:<6} {:<6} {:<9} {:<20} GUARDADO",
            "IP", "MAC", "554", "37777", "ONVIF", "¿DAHUA?", "MODELO"
        );
    }
    for h in &report.hosts {
        let saved = cfg.find(&h.ip.to_string());
        let model = h
            .model()
            .map(str::to_string)
            .or_else(|| saved.and_then(|d| d.model.clone()))
            .unwrap_or_else(|| "-".into());
        println!(
            "{:<16} {:<18} {:<4} {:<6} {:<6} {:<9} {:<20} {}",
            h.ip.to_string(),
            h.mac.as_deref().unwrap_or("?"),
            yes_no(h.rtsp()),
            yes_no(h.dahua_port()),
            yes_no(h.onvif.is_some()),
            h.verdict().label(),
            model,
            saved.map(|d| d.name.as_str()).unwrap_or("-"),
        );
    }

    if report.outside > 0 {
        eprintln!("({} equipo(s) respondieron por ONVIF fuera de {cidr}; no se muestran)", report.outside);
    }
    if let Some(hint) = report.onvif_hint(net::ufw_enabled()) {
        eprintln!("nota: {hint}");
    }
    eprintln!("{} equipo(s) en {:.1}s", report.hosts.len(), start.elapsed().as_secs_f64());
    Ok(())
}

// ---------------------------------------------------------------- go2rtc

fn confirm_overwrite(path: &Path, force: bool) -> Result<bool> {
    if force {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        bail!(
            "{} ya existe y es distinto. Usa --force para sobrescribirlo (se guarda copia .bak)",
            path.display()
        );
    }
    eprint!(
        "{} ya existe y es distinto. ¿Sobrescribir? Se guardará copia en .bak [s/N]: ",
        path.display()
    );
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "s" | "si" | "sí" | "y" | "yes"))
}

fn cmd_go2rtc(dir: &Path, out: Option<PathBuf>, force: bool, web: &str) -> Result<()> {
    let cfg = Config::load(dir)?;
    let all = cfg.select(None)?;
    let (devices, p2p_only): (Vec<&Device>, Vec<&Device>) = all.into_iter().partition(|d| !d.host.is_empty());
    for d in &p2p_only {
        eprintln!(
            "aviso: {} solo es accesible por P2P y go2rtc no habla el P2P de Dahua; lo omito. \
             Puedes usar `dvrctl tunnel {} --rtsp-port N` y apuntar go2rtc a 127.0.0.1:N",
            d.name,
            d.name
        );
    }
    if devices.is_empty() {
        bail!("no hay equipos con IP o dominio para go2rtc");
    }
    let secrets = Secrets::open(dir);
    let mut pairs = Vec::new();
    for d in &devices {
        pairs.push((*d, get_password(&secrets, d)?));
    }
    let yaml = go2rtc::render(&pairs);
    let path = match out {
        Some(p) => p,
        None => go2rtc::default_path()?,
    };

    match go2rtc::write_config(&path, &yaml, || confirm_overwrite(&path, force))? {
        WriteOutcome::Created => println!("Creado {} (permisos 600)", path.display()),
        WriteOutcome::Unchanged => println!("{} ya estaba al día; no se cambió nada", path.display()),
        WriteOutcome::Replaced { backup } => println!(
            "Actualizado {} (permisos 600). Copia anterior en {}",
            path.display(),
            backup.display()
        ),
    }

    let streams: u32 = devices.iter().map(|d| d.channels * 2).sum();
    println!("{streams} streams: <equipo>_ch<N> (principal) y <equipo>_ch<N>_sub (substream)");
    println!("\nVista múltiple (substreams):");
    for d in &devices {
        println!("  {}: {}", d.name, go2rtc::multiview_url(web, d));
    }
    println!(
        "\nPara que go2rtc cargue la configuración, reinicia el contenedor:\n  \
         docker restart go2rtc\n(cambia «go2rtc» por el nombre de tu contenedor; míralo con `docker ps`)"
    );
    Ok(())
}

// ---------------------------------------------------------------- add / list / remove

struct AddRequest {
    host: String,
    user: String,
    name: Option<String>,
    port: u16,
    rtsp_port: u16,
    channels: Option<u32>,
    connect: Option<Connect>,
}

async fn cmd_add(dir: &Path, req: AddRequest, password_stdin: bool) -> Result<()> {
    let AddRequest { host, user, name, port, rtsp_port, channels, connect } = req;
    let name = name.unwrap_or_else(|| config::default_name(&host));
    let mut cfg = Config::load(dir)?;
    if let Some(other) = cfg.devices.iter().find(|d| d.host == host && d.name != name) {
        bail!(
            "{host} ya está guardado como «{}». Usa `--name {}` para actualizarlo o `dvrctl remove {}`",
            other.name,
            other.name,
            other.name
        );
    }

    if channels == Some(0) {
        bail!("--channels debe ser al menos 1");
    }
    let password = read_password(&format!("Clave de {user}@{host}: "), password_stdin)?;
    eprintln!("Conectando con {host}…");
    let info = probe::probe(&host, port, &user, &password, channels).await?;
    let previous = cfg.find(&name).filter(|d| d.name == name).cloned();
    let serial = info.serial.clone().or_else(|| previous.as_ref().and_then(|p| p.serial.clone()));
    if let Some(sn) = &serial
        && let Some(other) = cfg.devices.iter().find(|d| d.name != name && d.serial.as_deref() == Some(sn))
    {
        bail!(
            "ese equipo (SN {sn}) ya está guardado como «{}». Usa `--name {}` para actualizarlo",
            other.name,
            other.name
        );
    }

    let secrets = Secrets::open(dir);
    let loc = secrets.set(&name, &password).context("no se pudo guardar la clave")?;

    let device = Device {
        name: name.clone(),
        host: host.clone(),
        user,
        channels: info.channels,
        http_port: port,
        rtsp_port,
        model: Some(info.model.clone()),
        serial: serial.clone(),
        connect: connect.or_else(|| previous.and_then(|p| p.connect)),
    };
    let mode = device.connect_mode();
    let replaced = cfg.upsert(device);
    cfg.save(dir)?;

    println!(
        "{} {name}: {}, {} canales en {host}",
        if replaced { "Actualizado" } else { "Añadido" },
        info.model,
        info.channels
    );
    match &serial {
        Some(sn) => println!("Número de serie {sn}: conexión «{}» (fuera de casa entra por P2P).", mode.label()),
        None => println!("El equipo no informó su número de serie: solo conexión local."),
    }
    println!("Guardado en {}", dir.join(config::DEVICES_FILE).display());
    report_stored(&loc);
    Ok(())
}

fn report_stored(loc: &Location) {
    match loc {
        Location::Keyring => println!("Clave guardada en el keyring del sistema."),
        Location::File { .. } => warn_stored(loc),
    }
}

#[allow(clippy::too_many_arguments)]
async fn cmd_add_p2p(
    dir: &Path,
    serial: &str,
    user: String,
    name: Option<String>,
    host: Option<String>,
    channels: Option<u32>,
    opts: &p2p::TunnelOpts,
    password_stdin: bool,
) -> Result<()> {
    let serial = p2p::validate_serial(serial)?.to_string();
    if channels == Some(0) {
        bail!("--channels debe ser al menos 1");
    }
    let mut cfg = Config::load(dir)?;
    let existing = cfg.devices.iter().find(|d| d.serial.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(&serial))).cloned();
    let name = name
        .or_else(|| existing.as_ref().map(|d| d.name.clone()))
        .unwrap_or_else(|| format!("dvr-{}", serial[serial.len().saturating_sub(4)..].to_ascii_lowercase()));
    if let Some(e) = &existing
        && e.name != name
    {
        bail!("ese equipo (SN {serial}) ya está guardado como «{}». Usa `--name {}` para actualizarlo", e.name, e.name);
    }
    let host = host
        .map(|h| h.trim().to_string())
        .or_else(|| existing.as_ref().map(|d| d.host.clone()))
        .unwrap_or_default();

    let password = read_password(&format!("Clave de {user}@{serial}: "), password_stdin)?;
    eprintln!("Abriendo túnel P2P con {serial}…");
    let tunnel = p2p::open(&serial, opts)
        .await
        .with_context(|| format!("no pude abrir el túnel P2P con {serial}"))?;
    eprintln!("Conectado por P2P ({}). Leyendo modelo y canales…", tunnel.route.label());
    let info = probe::probe("127.0.0.1", tunnel.http_port, &user, &password, channels)
        .await
        .with_context(|| format!("el túnel P2P con {serial} abrió, pero el equipo no respondió bien"))?;
    drop(tunnel);
    if let Some(reported) = &info.serial
        && !reported.eq_ignore_ascii_case(&serial)
    {
        eprintln!("aviso: el equipo dice tener el SN {reported}, no {serial}");
    }

    let secrets = Secrets::open(dir);
    let loc = secrets.set(&name, &password).context("no se pudo guardar la clave")?;
    let device = Device {
        name: name.clone(),
        connect: Some(if host.is_empty() { Connect::P2p } else { Connect::Auto }),
        host,
        user,
        channels: info.channels,
        http_port: opts.remote_http_port,
        rtsp_port: opts.remote_rtsp_port,
        model: Some(info.model.clone()),
        serial: Some(serial.clone()),
    };
    let mode = device.connect_mode();
    let replaced = cfg.upsert(device);
    cfg.save(dir)?;
    println!(
        "{} {name}: {}, {} canales, SN {serial} (conexión «{}»)",
        if replaced { "Actualizado" } else { "Añadido" },
        info.model,
        info.channels,
        mode.label()
    );
    println!("Guardado en {}", dir.join(config::DEVICES_FILE).display());
    report_stored(&loc);
    Ok(())
}

fn cmd_list(dir: &Path) -> Result<()> {
    let cfg = Config::load(dir)?;
    if cfg.devices.is_empty() {
        println!("No hay equipos guardados. Añade uno con `dvrctl add <ip> --user admin`.");
        return Ok(());
    }
    println!("{:<12} {:<22} {:<17} {:<9} {:<10} {:<8} MODELO", "NOMBRE", "HOST", "SN", "CONEXIÓN", "USUARIO", "CANALES");
    for d in &cfg.devices {
        let host = match (d.host.is_empty(), d.http_port) {
            (true, _) => "-".to_string(),
            (false, 80) => d.host.clone(),
            (false, p) => format!("{}:{p}", d.host),
        };
        println!(
            "{:<12} {:<22} {:<17} {:<9} {:<10} {:<8} {}",
            d.name,
            host,
            d.serial.as_deref().unwrap_or("-"),
            d.connect_mode().label(),
            d.user,
            d.channels,
            d.model.as_deref().unwrap_or("-")
        );
    }
    Ok(())
}

fn cmd_remove(dir: &Path, key: &str) -> Result<()> {
    let mut cfg = Config::load(dir)?;
    let Some(d) = cfg.remove(key) else {
        bail!("no hay ningún equipo guardado llamado o con IP «{key}». Mira `dvrctl list`");
    };
    Secrets::open(dir).delete(&d.name)?;
    cfg.save(dir)?;
    println!("Quitado {} ({}) y su clave.", d.name, d.place());
    Ok(())
}

// ---------------------------------------------------------------- set-ip

struct SetIpRequest {
    new_ip: Ipv4Addr,
    gateway: Ipv4Addr,
    mask: Option<Ipv4Addr>,
    yes: bool,
    wait: u64,
    skip_conflict_check: bool,
}

/// Returns why `ip` looks taken, if it does.
async fn ip_in_use(ip: Ipv4Addr) -> Option<String> {
    for port in [80, 554, 37777] {
        if net::port_open(IpAddr::V4(ip), port, Duration::from_millis(600)).await {
            return Some(format!("responde en el puerto {port}"));
        }
    }
    net::read_arp().get(&ip).map(|mac| format!("aparece en la tabla ARP con MAC {mac}"))
}

async fn cmd_set_ip(
    dir: &Path,
    target: &str,
    req: SetIpRequest,
    user: Option<String>,
    port: Option<u16>,
    password_stdin: bool,
) -> Result<()> {
    let mut cfg = Config::load(dir)?;
    let saved = cfg.find(target).cloned();
    let (host, http_port, user, password) = match &saved {
        Some(d) if d.host.is_empty() => bail!(
            "{} solo se conoce por P2P (SN). set-ip solo funciona en la red local: añade su IP con \
             `dvrctl add <ip> --name {}`",
            d.name,
            d.name
        ),
        Some(d) => {
            if user.is_some() || port.is_some() {
                eprintln!("aviso: {} está guardado; uso su usuario y puerto guardados", d.name);
            }
            let pw = get_password(&Secrets::open(dir), d)?;
            (d.host.clone(), d.http_port, d.user.clone(), pw)
        }
        None => {
            let user = user.unwrap_or_else(|| "admin".into());
            let pw = read_password(&format!("Clave de {user}@{target}: "), password_stdin)?;
            (target.to_string(), port.unwrap_or(80), user, pw)
        }
    };

    let client = Client::new(&host, http_port, &user, &password)?;
    let current = client
        .network_config()
        .await
        .with_context(|| format!("no pude leer la configuración de red de {host}"))?;

    let mask = req.mask.unwrap_or(current.mask);
    let subnet = Cidr::new(req.new_ip, net::mask_to_prefix(mask)?)?;
    if !subnet.contains(req.gateway) {
        bail!(
            "el gateway {} no está en la red de la IP nueva ({subnet}). Revisa --gateway o --mask",
            req.gateway
        );
    }
    if subnet.prefix < 31 && !subnet.hosts().any(|h| h == req.new_ip) {
        bail!("{} es la dirección de red o de broadcast de {subnet}; elige otra", req.new_ip);
    }
    if req.new_ip == req.gateway {
        bail!("la IP nueva no puede ser igual al gateway");
    }

    let label = saved.as_ref().map(|d| format!("{} ({host})", d.name)).unwrap_or(host.clone());
    println!("Equipo: {label}, interfaz {}", current.interface);
    println!("{:<9} {:<17} NUEVO", "", "ACTUAL");
    println!("{:<9} {:<17} {}", "IP", current.ip.to_string(), req.new_ip);
    println!("{:<9} {:<17} {}", "Máscara", current.mask.to_string(), mask);
    println!("{:<9} {:<17} {}", "Gateway", current.gateway.to_string(), req.gateway);
    println!("{:<9} {:<17} no", "DHCP", yes_no(current.dhcp));

    if current.ip == req.new_ip && current.mask == mask && current.gateway == req.gateway && !current.dhcp {
        println!("\nEl equipo ya tiene esa configuración; no hay nada que cambiar.");
        return Ok(());
    }

    if let Ok((local, _)) = net::detect_local_subnet()
        && !local.contains(req.new_ip)
    {
        println!(
            "\n⚠ Ojo: {} no está en tu red ({local}). Tras el cambio no podrás alcanzarlo desde este PC \
             sin cambiar tu propia configuración de red.",
            req.new_ip
        );
    }

    if req.new_ip != current.ip
        && !req.skip_conflict_check
        && let Some(why) = ip_in_use(req.new_ip).await
    {
        bail!(
            "la IP {} parece estar en uso ({why}). Elige otra o usa --skip-conflict-check",
            req.new_ip
        );
    }

    let path = Client::set_static_ip_path(&current.interface, req.new_ip, mask, req.gateway);
    println!("\nPetición: GET {}", client.url_for(&path));

    if !req.yes {
        println!("\nSimulación: no se cambió nada. Para aplicarlo, repite el comando con --yes");
        return Ok(());
    }

    client.set_static_ip(&current.interface, req.new_ip, mask, req.gateway).await?;
    println!("✓ El equipo aceptó el cambio (OK).");

    if let Some(d) = &saved
        && let Some(dev) = cfg.find_mut(&d.name)
    {
        dev.host = req.new_ip.to_string();
        cfg.save(dir)?;
        println!("devices.toml actualizado: {} → {}", d.name, req.new_ip);
    }

    if req.new_ip != current.ip && req.wait > 0 {
        println!("Esperando a que responda en {}:{http_port} (hasta {}s)…", req.new_ip, req.wait);
        let deadline = Instant::now() + Duration::from_secs(req.wait);
        loop {
            if net::port_open(IpAddr::V4(req.new_ip), http_port, Duration::from_secs(1)).await {
                println!("✓ {} responde.", req.new_ip);
                break;
            }
            if Instant::now() >= deadline {
                eprintln!(
                    "⚠ {} no responde tras {}s. Puede tardar más en reiniciar la red; compruébalo con `dvrctl scan`.",
                    req.new_ip, req.wait
                );
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- urls / view

/// Resolves a device (local or P2P, see `connect`), telling the user what happens and why.
async fn reach(d: &Device, opts: &p2p::TunnelOpts) -> Result<Endpoint> {
    let sn = d.serial.as_deref().unwrap_or("?");
    let place = format!("{}:{}", d.host, d.http_port);
    let ep = endpoint::resolve_notify(d, opts, |why| {
        eprintln!("{}: {}; conectando por P2P (SN {sn})…", d.name, why.explain(&place));
    })
    .await?;
    match ep.via {
        // The reason was already printed before opening the tunnel.
        Via::P2p(_) => eprintln!("{}: conectado por {}", d.name, ep.via.label()),
        Via::Local if d.connect_mode() == Connect::Auto => eprintln!("{}: conectado por {}", d.name, ep.summary(d)),
        Via::Local => {}
    }
    Ok(ep)
}

/// Keeps the process (and so the tunnels) alive until one of them dies.
async fn hold_tunnels(tunnels: Vec<(String, p2p::Tunnel)>) -> Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(tunnels.len().max(1));
    for (name, mut t) in tunnels {
        let tx = tx.clone();
        tokio::spawn(async move {
            let why = t.wait_down().await;
            let _ = tx.send((name, why)).await;
            drop(t);
        });
    }
    drop(tx);
    match rx.recv().await {
        Some((name, why)) => bail!("el túnel P2P con {name} se cayó: {why}"),
        None => Ok(()),
    }
}

async fn cmd_urls(dir: &Path, key: Option<&str>, only: Option<Stream>) -> Result<()> {
    let cfg = Config::load(dir)?;
    let devices = cfg.select(key)?;
    let secrets = Secrets::open(dir);
    let opts = p2p::TunnelOpts::default();
    let mut tunnels = Vec::new();
    for d in devices {
        let pw = get_password(&secrets, d)?;
        let ep = reach(d, &opts).await?;
        let at = ep.device(d);
        match only {
            Some(stream) => {
                for ch in 1..=d.channels {
                    println!("{}", rtsp::url(&at, &pw, ch, stream));
                }
            }
            None => {
                println!("# {} ({}, {}) — {} canales", d.name, d.place(), ep.via.label(), d.channels);
                for ch in 1..=d.channels {
                    for stream in [Stream::Main, Stream::Sub] {
                        println!("canal {ch:<2} {:<9} {}", stream.label(), rtsp::url(&at, &pw, ch, stream));
                    }
                }
            }
        }
        if let Some(t) = ep.tunnel {
            tunnels.push((d.name.clone(), t));
        }
    }
    let _ = std::io::stdout().flush();
    if tunnels.is_empty() {
        return Ok(());
    }
    eprintln!(
        "Las URLs por P2P (127.0.0.1) solo funcionan mientras este comando siga abierto; por el túnel \
         RTSP solo va por TCP. Ctrl+C para cerrarlo."
    );
    hold_tunnels(tunnels).await
}

async fn cmd_view(
    dir: &Path,
    key: Option<&str>,
    stream: Stream,
    separate: bool,
    channel: Option<u32>,
    sound: bool,
) -> Result<()> {
    let cfg = Config::load(dir)?;
    let devices = cfg.select(key)?;
    let secrets = Secrets::open(dir);
    let opts = p2p::TunnelOpts::default();
    let mut tiles = Vec::new();
    // Tunnels live until mpv exits.
    let mut endpoints = Vec::new();
    for d in &devices {
        if let Some(c) = channel
            && (c == 0 || c > d.channels)
        {
            bail!("{} tiene canales 1 a {}; no existe el canal {c}", d.name, d.channels)
        }
        let pw = get_password(&secrets, d)?;
        let ep = reach(d, &opts).await?;
        let at = ep.device(d);
        let channels: Vec<u32> = match channel {
            Some(c) => vec![c],
            None => (1..=d.channels).collect(),
        };
        // DESCRIBEs in series, one connection at a time.
        let mut describer = rtsp::Describer::new(&at.host, at.rtsp_port);
        for ch in channels {
            // With --audio, ask which channels carry it (needed to mix them in a grid).
            let audio = if sound {
                match describer.describe(&d.user, &pw, ch, stream, DESCRIBE_TIMEOUT).await {
                    Ok(info) => {
                        if let Some(codec) = &info.audio {
                            eprintln!("{} canal {ch}: audio {}", d.name, rtsp::codec_label(codec));
                        }
                        info.has_audio()
                    }
                    Err(e @ ApiError::Auth { .. }) => return Err(e.into()),
                    Err(e) => {
                        eprintln!("aviso: {} canal {ch}: no pude ver si trae audio ({e})", d.name);
                        false
                    }
                }
            } else {
                false
            };
            tiles.push(Tile { title: format!("{} canal {ch}", d.name), url: rtsp::url(&at, &pw, ch, stream), audio });
        }
        drop(describer); // closed before mpv connects
        endpoints.push(ep);
    }

    let title = match devices.as_slice() {
        [d] => format!("dvrctl — {}", d.name),
        many => format!("dvrctl — {} equipos", many.len()),
    };
    if sound && !tiles.iter().any(|t| t.audio) {
        let hint = if stream == Stream::Sub { "; prueba con --main (a veces el audio solo va en el principal)" } else { "" };
        eprintln!("aviso: ninguno de estos canales trae audio en el stream {}{hint}", stream.label());
    }
    let plans =
        if separate { view::separate_plans(&tiles, sound) } else { vec![view::grid_plan(&tiles, &title, sound)] };
    let muted = if sound { "con sonido" } else { "silenciado; `m` en mpv activa el sonido" };
    eprintln!("Abriendo {} canal(es) ({}, {muted}) en mpv…", tiles.len(), stream.label());
    let result = tokio::task::spawn_blocking(move || view::run(plans))
        .await
        .context("el hilo que espera a mpv falló")?;
    drop(endpoints);
    result
}

// ---------------------------------------------------------------- streams (audio)

const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(8);

/// One cell of the `streams` table (errors are listed under the table).
fn stream_cell(r: &Result<rtsp::StreamInfo, String>) -> String {
    match r {
        Ok(i) => {
            let video = i.video.as_deref().map(rtsp::codec_label).unwrap_or_else(|| "sin video".into());
            match &i.audio {
                Some(a) => format!("{video} + audio {}", rtsp::codec_label(a)),
                None => format!("{video}, sin audio"),
            }
        }
        Err(_) => "error (ver abajo)".into(),
    }
}

async fn cmd_streams(dir: &Path, key: Option<&str>) -> Result<()> {
    let cfg = Config::load(dir)?;
    let devices = cfg.select(key)?;
    let secrets = Secrets::open(dir);
    let opts = p2p::TunnelOpts::default();
    let mut only_main = Vec::new();
    for d in devices {
        let pw = get_password(&secrets, d)?;
        let ep = reach(d, &opts).await?;
        let at = ep.device(d);
        // Channel names help find a camera ("Entrada"); not fatal if the firmware lacks them.
        let titles = match Client::new(&at.host, at.http_port, &d.user, &pw)?.channel_titles().await {
            Ok(t) => t,
            Err(e @ ApiError::Auth { .. }) => return Err(e.into()),
            Err(_) => Vec::new(),
        };
        println!("\n{} ({}, {})", d.name, d.place(), ep.via.label());
        let mut rows = vec![["CANAL".to_string(), "NOMBRE".into(), "PRINCIPAL".into(), "SUB".into()]];
        let mut errors = Vec::new();
        // In series: one connection at a time through the tunnel.
        let mut describer = rtsp::Describer::new(&at.host, at.rtsp_port);
        for ch in 1..=d.channels {
            let mut cells = Vec::new();
            for stream in [Stream::Main, Stream::Sub] {
                match describer.describe(&d.user, &pw, ch, stream, DESCRIBE_TIMEOUT).await {
                    // Never keep going with a wrong password: Dahua locks the account.
                    Err(e @ ApiError::Auth { .. }) => return Err(e.into()),
                    Err(e) => {
                        errors.push(format!("canal {ch} {}: {e}", stream.label()));
                        cells.push(Err(e.to_string()));
                    }
                    Ok(info) => cells.push(Ok(info)),
                }
            }
            let has = |i: usize| cells[i].as_ref().is_ok_and(|s| s.has_audio());
            if has(0) && !has(1) && cells[1].is_ok() {
                only_main.push(format!("{} canal {ch}", d.name));
            }
            let name = titles.get(ch as usize - 1).cloned().unwrap_or_default();
            rows.push([ch.to_string(), name, stream_cell(&cells[0]), stream_cell(&cells[1])]);
        }
        let widths: Vec<usize> =
            (0..4).map(|c| rows.iter().map(|r| r[c].chars().count()).max().unwrap_or(0)).collect();
        for r in &rows {
            let line: Vec<String> = r.iter().zip(&widths).map(|(v, w)| format!("{v:<w$}")).collect();
            println!("{}", line.join("  ").trim_end());
        }
        for e in &errors {
            println!("  error: {e}");
        }
    }
    if !only_main.is_empty() {
        println!(
            "\nCon audio solo en el principal (HD): {}. En SD no se oiría. Se puede activar el audio del \
             substream en el DVR (Cámara › Codificación › Substream › Audio); dvrctl no lo cambia.",
            only_main.join(", ")
        );
    }
    Ok(())
}

// ---------------------------------------------------------------- tunnel (P2P)

async fn cmd_tunnel(dir: &Path, target: &str, mut opts: p2p::TunnelOpts, user: &str) -> Result<()> {
    let cfg = Config::load(dir).unwrap_or_default();
    let (serial, user) = match cfg.find(target.trim()) {
        Some(d) => {
            let Some(sn) = d.serial.clone() else {
                bail!(
                    "{} no tiene número de serie guardado. Si está en la red local, `dvrctl add {} --name {}` lo lee solo",
                    d.name,
                    if d.host.is_empty() { "<ip>" } else { &d.host },
                    d.name
                );
            };
            opts.remote_http_port = d.http_port;
            opts.remote_rtsp_port = d.rtsp_port;
            (sn, d.user.clone())
        }
        None => (target.trim().to_string(), user.to_string()),
    };
    let (serial, user, opts) = (serial.as_str(), user.as_str(), &opts);
    let how = match opts.mode {
        p2p::Mode::Auto => "directo y, si no se puede, relay",
        p2p::Mode::Direct => "solo directo",
        p2p::Mode::Relay => "relay",
    };
    eprintln!("Abriendo túnel P2P con {} ({how})…", serial.trim());
    let mut tunnel = p2p::open(serial, opts)
        .await
        .with_context(|| format!("no pude abrir el túnel P2P con {}", serial.trim()))?;

    println!(
        "Túnel P2P abierto con {} ({}). Solo escucha en 127.0.0.1.",
        serial.trim(),
        tunnel.route.label()
    );
    println!("  HTTP  127.0.0.1:{:<5}  →  puerto {} del equipo", tunnel.http_port, opts.remote_http_port);
    println!("  RTSP  127.0.0.1:{:<5}  →  puerto {} del equipo", tunnel.rtsp_port, opts.remote_rtsp_port);
    println!("Prueba (cambia CLAVE por la del equipo; por el túnel RTSP solo funciona por TCP):");
    println!(
        "  ffplay -rtsp_transport tcp \"rtsp://{user}:CLAVE@127.0.0.1:{}/cam/realmonitor?channel=1&subtype=1\"",
        tunnel.rtsp_port
    );
    println!("Ctrl+C para cerrarlo.");
    let _ = std::io::stdout().flush();

    let why = tunnel.wait_down().await;
    bail!("el túnel P2P con {} se cayó: {why}", serial.trim())
}

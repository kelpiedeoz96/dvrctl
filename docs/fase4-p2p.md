# Fase 4 – Conexión P2P por número de serie (como SmartPSS)

Objetivo: que dvrctl (CLI y GUI) se conecte a un DVR **desde fuera de la casa** sabiendo solo su
**número de serie (SN)**, usuario y clave, igual que SmartPSS/DMSS. Sin abrir puertos, sin IP pública,
sin SmartPSS ni Wine, y sin depender de un binario externo.

## Lo que ya sabemos (probado el 2026-11-29)

- El DVR `192.168.1.108` tiene SN `ABC0123456789XY`, P2P activo, política `p2p,udprelay`.
- Con `dh-p2p` (https://github.com/khoanguyen-3fc/dh-p2p, MIT, copia local en `~/src/dh-p2p`):
  - Modo **directo** desde la misma LAN: **timeout** en el hole punching (el router no hace NAT loopback).
  - Modo **relay** (`--relay`): `PTCP session established` → RTSP por `127.0.0.1:1554` funciona.
- RTSP por el túnel **solo funciona por TCP** (`protocols=tcp`). La GUI ya usa `protocols=tcp` en `rtspsrc`; la CLI (`mpv`) debe forzar `--rtsp-transport=tcp`.
- SmartPSS hace lo mismo: abre puertos locales aleatorios (HTTP, RTSP, TCP 37777) que tunelizan al equipo.

## Cómo funciona dh-p2p (resumen para portarlo)

- `src/dh.rs` → `p2p_handshake(socket, serial, relay)`: habla con `www.easy4ipcloud.com:8800` (DHGET/DHPOST
  sobre UDP, auth WSSE con SHA1+base64, XML en el cuerpo), pide el relay y abre la sesión PTCP.
- `src/ptcp.rs` → protocolo PTCP (TCP encapsulado en UDP): `Sync`, `Heartbeat`, `Bind(realm, puerto_remoto)`,
  `Payload`, `Status("CONN"/"DISC")`.
- `src/main.rs` + `src/process.rs`: un listener TCP local; cada conexión entrante es un "realm" nuevo
  que hace `Bind(realm, remote_port)` dentro de **la misma sesión PTCP**.
  ⇒ Una sola sesión puede llevar **varios puertos remotos** (80 y 554) a la vez: basta con
  varios listeners que hagan `Bind` con puertos distintos.
- Problemas a corregir al portarlo: `unwrap()`/`panic!` por todos lados, sin timeouts en varias lecturas,
  sin reconexión, y logs que imprimen todo el tráfico.

## Diseño

### 1. `dvrctl-core/src/p2p/` (módulo nuevo, código portado de dh-p2p)

- `wire.rs`: peticiones DH (DHGET/DHPOST + WSSE) y parser de respuestas. Cambiar `xml-rs` por extracción
  simple de etiquetas (`<DS>`, `<US>`, `<Address>`, `<Agent>`, `<Token>`, `<PubAddr>`, `<LocalAddr>`).
- `ptcp.rs`: port de `ptcp.rs` sin panics; todo devuelve `Result`.
- `tunnel.rs`: API pública:

  ```rust
  pub struct Tunnel { pub http_port: u16, pub rtsp_port: u16, /* handle para cerrarlo */ }
  pub async fn open(serial: &str, opts: TunnelOpts) -> Result<Tunnel, P2pError>;
  // Escucha en 127.0.0.1:0 (puertos aleatorios) → remoto 80 y 554 en UNA sesión PTCP.
  // Intenta directo y, si falla en ~5 s, cae a relay automáticamente.
  // Heartbeat cada 5 s; si se cae, avisa (canal/estado) para que la GUI reconecte.
  ```
- `P2pError` con mensajes útiles: "el equipo no está en línea en el servidor P2P", "el equipo pide
  autenticación P2P (no soportado)" (respuesta 403), "timeout con el relay", etc.
- Dependencias: lo mínimo. `sha1` y `base64` (pequeñas) son aceptables; `chrono` → formatear la fecha con
  `SystemTime`; `rand` → `crate::random_bytes`; `async-trait` → funciones normales. Justificar en el commit.
- Licencia: dh-p2p es MIT → dejar la atribución en la cabecera del módulo y en el README.
- Logs: nada de volcar paquetes salvo con `DVRCTL_P2P_DEBUG=1`.

### 2. Config (`config.rs`)

Campos nuevos en `Device` (con `serde(default)` para no romper `devices.toml` existentes):

```toml
[[device]]
name = "dvr-108"
host = "192.168.1.108"
serial = "ABC0123456789XY"   # opcional
connect = "auto"             # "local" | "p2p" | "auto" (por defecto "local" si no hay serial, "auto" si hay)
```

- **auto**: probar `host:http_port` con timeout corto (~1,5 s). Si responde, leer su SN **sin clave**
  (realm `Login to <SN>` del 401) y usar local solo si coincide con el guardado. Si no responde, el SN
  es distinto o no se puede leer → P2P por SN, sin mandar la clave a esa IP. Mostrar el motivo.
- El SN no es secreto (va en `devices.toml`); la clave sigue solo en el keyring.

### 3. Leer el SN automáticamente

- `dahua.rs`: `serial_number()` → `GET /cgi-bin/magicBox.cgi?action=getSerialNo` (responde `sn=...`).
- `probe.rs` / "Probar conexión": si el equipo está en la LAN, leer y guardar el SN solo.
  Así el usuario agrega el equipo una vez en casa y afuera funciona sin hacer nada.
- Añadirlo al servidor falso del testkit y a los tests.

### 4. Uso del túnel

- Función común en core, p. ej. `resolve(device) -> Endpoint { host, http_port, rtsp_port, via_p2p, _tunnel }`:
  devuelve el equipo local tal cual, o abre el túnel y devuelve `127.0.0.1` + puertos del túnel.
  El túnel vive mientras viva el `Endpoint` (un túnel por equipo, compartido por todos sus canales).
- `rtsp::url()` y el cliente CGI usan el `Endpoint`, no `device.host` directamente.
- GUI: indicador en el árbol ("Local" / "P2P" / "P2P relay"); `reconnect.rs` reabre el túnel si se cae
  (backoff igual que ahora; nunca reintentar con error de autenticación).
- CLI: `dvrctl add-p2p <SN> --user admin` (pide clave, abre túnel, detecta canales y modelo, guarda),
  `dvrctl tunnel <dispositivo>` (abre el túnel y muestra los puertos locales; útil para go2rtc/ffplay),
  y `view`/`urls` respetan `connect`. `mpv` con `--rtsp-transport=tcp`.
- Diálogo "Añadir/Editar": campo **Número de serie (P2P)** y selector **Conexión: Auto / Local / P2P**.
  Con P2P el campo Host se puede dejar vacío.

## Seguridad

- Listeners del túnel **solo en 127.0.0.1**, nunca en 0.0.0.0 (SmartPSS abre en 0.0.0.0; nosotros no).
- La clave nunca en la URL ni en logs (igual que ahora).
- Los tests **no** deben tocar `easy4ipcloud.com` ni los equipos reales: probar `wire.rs`/`ptcp.rs` con
  paquetes capturados (bytes fijos) y un "servidor P2P falso" en 127.0.0.1 si hace falta.

## Hitos (parar después de cada uno para que el usuario pruebe)

- **4a**: módulo `p2p` en core + `dvrctl tunnel <SN>` en la CLI. Prueba: abrir túnel con el SN real y ver
  con `ffplay -rtsp_transport tcp` (relay desde casa; directo desde los datos del celular).
- **4b**: `serial` y `connect` en la config, `getSerialNo`, modo `auto`, `add-p2p`, `view`/`urls` por P2P.
- **4c**: GUI: campos en el diálogo, indicador Local/P2P, reconexión del túnel.
- Commit al terminar cada hito.

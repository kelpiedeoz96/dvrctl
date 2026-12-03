# dvrctl

Herramienta CLI (y más adelante GUI) en Rust, liviana, para Linux, que reemplaza
a SmartPSS / ConfigTool de Dahua para gestionar DVR/NVR/cámaras.

## Entorno del usuario

- SO: CachyOS (Arch). Shell: **Fish**.
- **Todo script o comando que se le dé al usuario debe ir en sintaxis Fish**
  (`set -x VAR valor`, `and`/`or`, `(cmd)` en vez de `$(cmd)`, sin `export`, sin heredocs bash).
- Equipos de prueba: dos DVR en la LAN con 4 canales cada uno (en los ejemplos, `192.168.1.108` y `.109`)
  y uno remoto solo por P2P. Los datos reales del usuario están en `CLAUDE.local.md` (privado, no se sube).

## Repo público

- GitHub: `kelpiedeoz96/dvrctl` (MIT). **Solo se sube la rama `main`**; ningún dato real del usuario (IPs, números de
  serie, nombres de equipos/locales/canales, modelos, correo) va al repo: usar ejemplos genéricos (`dvr-casa`,
  `192.168.1.108`, `ABC0123456789XY`). Los datos reales están en `CLAUDE.local.md` (ignorado por git).
- Commits con el correo noreply de GitHub (ya configurado en `.git/config` del repo).

## Reglas obligatorias

1. **Preguntar antes de ejecutar cualquier comando que modifique la red de los equipos**
   (p. ej. `dvrctl set-ip ... --yes`, cualquier `setConfig` real, reinicios).
   Escanear y leer configuración sí está permitido sin preguntar.
2. **Credenciales**: las claves se guardan solo en el keyring del sistema (crate `keyring`).
   Nunca en texto plano, nunca en `devices.toml`, nunca en el repo, nunca en logs ni en
   mensajes de error. Al imprimir URLs RTSP con clave, solo cuando el usuario lo pide
   explícitamente (`dvrctl urls`).
   **Fallback**: si no hay keyring del sistema disponible (sin Secret Service, etc.), guardar
   en un archivo con permisos `600` (`~/.config/dvrctl/credentials.toml`) y **avisar al
   usuario** claramente cada vez que se use el fallback.
3. **Pocas dependencias**: clap, tokio, reqwest, serde, toml, keyring, y lo mínimo extra
   justificado. Antes de añadir una crate nueva, considerar si se puede evitar.
4. **Código claro** y **errores con mensajes útiles** (qué falló, con qué equipo/IP, y qué
   puede hacer el usuario). Nada de `unwrap()` en rutas que dependan de red/entrada del usuario.
5. **Tests con servidor falso** para la API CGI de Dahua (incluida digest auth). Los tests
   **nunca deben tocar los equipos reales** (ni los del usuario ni ninguna IP de la LAN):
   solo el servidor falso en `127.0.0.1`. Tampoco deben tocar el keyring real ni
   `~/.config/dvrctl` del usuario (usar directorios temporales).
6. **Trabajo por fases**: completar una fase y **parar para que el usuario la pruebe**
   antes de empezar la siguiente.

## Fases

### Fase 1 – CLI
- `dvrctl scan [red]`: escanea la subred (puertos 554 y 37777, timeout corto, concurrente),
  muestra IP, MAC y si parece Dahua. Autodetecta la subred si no se pasa.
- `dvrctl add <ip> --user admin`: pide la clave sin eco, la guarda en el keyring, detecta
  cuántos canales tiene y guarda el equipo en `~/.config/dvrctl/devices.toml`.
- `dvrctl set-ip <ip> --new-ip X --gateway Y --yes`: IP fija vía API CGI.
  **Sin `--yes` solo muestra lo que haría (dry-run).**
- `dvrctl urls`: imprime las URLs RTSP de todos los canales.
- `dvrctl view [dispositivo]`: abre los canales en substream lanzando `mpv`.

### Fase 2
- Descubrimiento ONVIF WS-Discovery.
- Generar el YAML de configuración de go2rtc.

### Fase 3
- Interfaz gráfica ligera (proponer egui o iced) con cuadrícula de video.

### Fase 4 – P2P por número de serie (completa, v0.4.0)
Plan completo en `docs/fase4-p2p.md` (hitos 4a CLI `tunnel`, 4b config/`add-p2p`, 4c GUI).
Aprendido con el equipo real (2026-11-29):
- Desde la LAN el directo falla (sin NAT loopback). En modo auto se reutiliza la sesión relay del mismo handshake.
- Si se pidió la firma (0x17), el equipo **no pasa datos** por relay hasta autenticar con ella (0x19→0x1a, 0x1b).
- Repetir el handshake entero tras un directo fallido no funciona (el equipo sigue atado a la primera sesión).
- El 0x18 cuenta en la secuencia del equipo: no "deshacer" contadores.
- Por P2P se usan como puertos remotos los `http_port`/`rtsp_port` guardados del equipo.
- El SN se lee **sin clave**: el 401 trae `realm="Login to <SN>"` (`Client::serial_without_login`). En `auto`, si la IP
  responde pero el SN no coincide (o no se puede leer), se va por P2P **sin mandarle la clave** a esa IP
  (`endpoint::Why`: motivo mostrado en CLI y GUI).
- Tras cerrar un túnel, el equipo tarda unos segundos en aceptar otro (relay-channel sin respuesta): el backoff lo cubre.
- GUI (4c): `App::routes` = una ruta por equipo (`Resolving`/`Ready`/`Failed`) compartida por sus celdas; el
  `Request` de la celda incluye `host:puerto`. Los reintentos de celda pasan por `App::on_retry` (en auto
  local se revalida IP+SN; túnel caído → se reabre). `tree::RouteStatus` = indicador del árbol.
  `DVRCTL_GUI_SCRIPT` acepta `cortar-p2p` (cierra los túneles para probar la reconexión).
- Probado por el usuario (2026-12-02): `view` y GUI por local con SN verificado (8 canales HD, primer frame < 1,1 s).
  Falta probar P2P desde fuera de casa (datos del celular).
- mpv en Hyprland: ventana vacía (`CM Surface already exists`, `VK_ERROR_SURFACE_LOST_KHR`) → `vo=gpu` +
  `gpu-api=opengl` en `~/.config/mpv/mpv.conf` (anotado en el README, «Problemas conocidos»).
- Hechos: 4a (`tunnel`), 4b (`serial`/`connect`, `getSerialNo`, `add-p2p`, `urls`/`view`/`tunnel <equipo>` por P2P),
  4c (GUI: campos SN/Conexión, indicador Local/P2P con motivo, reconexión del túnel, verificación de SN en auto).

### Fase 5 – Audio (completa, v0.5.0)
Hitos: **5a** detección (`rtsp::describe` = `DESCRIBE` RTSP propio con digest, `parse_sdp`, `codec_label`;
`Client::channel_titles`; `dvrctl streams`; `view` silenciado por defecto y `--audio`, en cuadrícula `amix` de
`[aidN]`, numerados solo entre los streams con audio), **5b** GUI (botón de altavoz y volumen en celdas con audio,
silenciado por defecto, una sola celda suena a la vez, estado por canal en `gui.toml`, igual por P2P; si solo el
principal trae audio, la celda pasa a HD mientras suena, con aviso; no se toca la config del DVR).
- Testkit: `FakeRtsp` (DESCRIBE + digest, audio configurable por canal/subtype; `failed_logins()`).
- Hecho 5a (2026-12-03). Resultado real: un solo canal con audio en los equipos del usuario (el canal 5 de
  `dvr-remoto`, G.711 A-law 8 kHz), **solo en el principal**; el substream no lleva audio. No cambiar la config
  del DVR sin preguntar. Detalle real en `CLAUDE.local.md`.
- **PTCP fiable** (2026-12-03): el relay pierde y duplica datagramas y el equipo retransmite lo no confirmado. Antes
  contábamos los duplicados en `recv` → contadores desincronizados → el equipo dejaba de aceptar binds y la sesión
  moría (streams fallaba del canal 3 en adelante; HD se cortaba a los ~10 s). Ahora `ptcp::Session`: entrega en orden
  (duplicados fuera, adelantados en búfer), ack = siguiente byte esperado, cola de no confirmados con retransmisión
  (RTO 600 ms ×2 hasta 8×, `max_retransmits` 8 → túnel caído) y retransmisión rápida con acks repetidos.
  `FakeP2p` con `loss_every`/`dup_every` (par PTCP fiable go-back-N; `bad_acks()`; `FAKE_DEBUG=1`). Probado: `dvr-remoto`
  canal 5 HD+audio 5 min por relay sin cortes (4 fuera de orden, 4 duplicados, 14 retransmitidos, todo recuperado).
- Dahua responde **un solo DESCRIBE por conexión RTSP** (el 2.º → 400 y cierra): `rtsp::Describer` usa una conexión por
  consulta, en serie. `ApiError::Rtsp` para errores de conexión RTSP (antes decía "puerto HTTP").
- **Cierre de conexiones por el túnel**: con FIN el túnel espera `drain_after_eof` (5 s, por el medio cierre de
  `nc`) antes del DISC; con reset (linger 0) manda el DISC al momento. `rtsp::Describer` cierra con reset: si no,
  los 8 DESCRIBE seguidos de la GUI dejaban ~12 conexiones abiertas en el equipo y el video se ahogaba (1 fps).
- Hecho 5b (2026-12-03): `player.rs` rama de audio (rtspsrc → decodebin3 → audioconvert → audioresample →
  volume → autoaudiosink) solo si el stream trae audio (`Event::AudioFound`, `Sound`); `cell.rs` altavoz +
  volumen (oculto sin audio); `app.rs` `AudioAvail` por canal (DESCRIBE en segundo plano, `Describer` en serie,
  un reintento si no responde; nunca tras `Auth`), una sola celda suena (`on_sound`), HD forzado mientras suena
  si solo el principal trae audio (`AUDIO_HD_NOTE`); `session.rs` `[[audio]]` por canal. Patrón de prueba:
  canal 1 con tono solo en HD. Guion: `sonido N on|off`, `volumen N 0-150`. Probado con `dvr-remoto` canal 5 por
  relay (4 celdas a fps completos, audio G.711 llegando, HD↔SD al activar/silenciar). Probado por el usuario
  (2026-12-03): `dvr-remoto` canal 5 suena, HD por el audio, 12 fps. Falta que pruebe varias celdas a la vez,
  silenciar/volver a SD y reabrir para ver que recuerda el volumen.
- `Gdk-WARNING ... gdk_frame_timings_presented() called on discarded frame`: interno de GTK 4.24 en Hyprland
  (reloj de cuadros/presentation feedback), no lo provoca nuestro código; anotado en README.
- Plugins GStreamer de audio ya instalados (alawdec/mulawdec, avdec_aac/fdkaacdec, volume, pipewiresink).

## API Dahua (referencia)

- HTTP con **digest auth**.
- Leer red: `GET /cgi-bin/configManager.cgi?action=getConfig&name=Network`
- Fijar IP:
  `GET /cgi-bin/configManager.cgi?action=setConfig&Network.eth0.DhcpEnable=false&Network.eth0.IPAddress=..&Network.eth0.SubnetMask=..&Network.eth0.DefaultGateway=..`
  Responde `OK`; el equipo tarda unos segundos en aplicar la IP nueva.
- RTSP: `rtsp://user:pass@IP:554/cam/realmonitor?channel=N&subtype=0` (principal) o `subtype=1` (sub).

## Estructura del código (workspace)

- `crates/dvrctl-core`: librería. `digest.rs` (digest MD5 propio), `dahua.rs` (cliente CGI; `ApiError::Auth`
  nunca se reintenta: Dahua bloquea la cuenta), `secrets.rs` (keyring Secret Service con fallback
  `credentials.toml` 600; `DVRCTL_SECRET_BACKEND=file` fuerza el archivo), `config.rs` (`devices.toml`;
  `DVRCTL_CONFIG_DIR`), `net.rs` (CIDR, subred, ARP, escaneo TCP), `onvif.rs` (WS-Discovery y fusión por IP),
  `go2rtc.rs` (YAML 600, escrito en el mismo inode, `.bak`), `rtsp.rs`, `discover.rs` (escaneo puertos+ONVIF+ARP
  y veredicto Dahua, compartido por CLI y GUI), `probe.rs` ("probar equipo": modelo y canales; `is_local_host`),
  `p2p/` (Fase 4, portado de dh-p2p MIT: `wire.rs` DH+WSSE, `ptcp.rs`, `handshake.rs`, `tunnel.rs`; listeners solo en
  127.0.0.1; `DVRCTL_P2P_DEBUG=1`; `DVRCTL_P2P_SERVER` cambia la nube, los tests lo usan siempre),
  `endpoint.rs` (`resolve(device)` → host local o túnel P2P según `connect`; usar siempre esto, no `device.host`).
  `Device` tiene `serial` y `connect` (local/p2p/auto, por defecto auto si hay serial); `host` puede estar vacío (solo P2P).
- `crates/dvrctl-cli`: binario `dvrctl`. `view.rs` (mpv; URLs con clave en archivos 600, no en argv).
  No debe depender de GTK/GStreamer (comprobar con `cargo tree -p dvrctl-cli`).
- `crates/dvrctl-gui`: binario `dvrctl-gui` (GTK4 ≥ 4.20 + GStreamer). `app.rs` (ventana, cuadrícula,
  qué reproduce cada celda), `cell.rs` (celda: cambio make-before-break sin pantalla negra, fallback HD↔SD,
  timeout de primer frame 10 s, menú de calidad por celda), `player.rs` (pipeline; la clave va en `user-pw`
  de rtspsrc, nunca en la URL), `layout.rs`, `session.rs` (calidad + `gui.toml`, sin claves),
  `script.rs` (`DVRCTL_GUI_SCRIPT`), `tree.rs` (árbol + arrastrar + menú Editar/Quitar), `add_dialog.rs`,
  `search_dialog.rs`, `forms.rs` (validar/guardar/quitar equipos, testeable), `reconnect.rs` (backoff 2→30 s
  y detector de congelado, 10 s), `runtime.rs` (tokio en hilos
  aparte; resultados vuelven al hilo de GTK). La app es `NON_UNIQUE` y cerrar la ventana principal cierra los diálogos.
- `crates/dvrctl-testkit`: servidor Dahua falso y respondedor ONVIF falso en 127.0.0.1 (independiente del core).

`cargo build`/`cargo test` en la raíz excluyen la GUI; `cargo test --workspace` la incluye.
Comprobar: `cargo test --workspace` y `cargo clippy --workspace --all-targets`.

## GUI: notas

- Variables de depuración: `DVRCTL_GUI_OPEN=dvr-108:1,dvr-109:2`, `DVRCTL_GUI_TEST_SOURCE=1` (patrón local,
  sin cámaras; `=hd-falla` hace fallar HD a propósito contra 127.0.0.1:1), `DVRCTL_GUI_STATS=1` (fps,
  decodificador y cambios de estado), `DVRCTL_GUI_DECODER=va|nv|sw`, `DVRCTL_GUI_SCRIPT="5:max 0; 15:restaurar;
  20:calidad hd; 25:celda 1 sd; 30:layout 9; 35:añadir; 36:buscar; 40:salir"` (acciones temporizadas para probar
  sin clics; no hay ydotool/wtype en el equipo). `captura ruta.png` renderiza la ventana a PNG desde GTK (capturas
  de `docs/img/`: sin transparencia de Hyprland ni cursor; hacerlas con el patrón de prueba y equipos genéricos).
  Para probar la GUI sin tocar la config real: `DVRCTL_CONFIG_DIR` temporal con una copia de devices.toml.
- Calidad: global Auto/SD/HD (Auto = SD en cuadrícula, HD maximizada) y por celda "Usar la global"/Auto/SD/HD,
  que gana sobre la global. Se guarda en `gui.toml`.
- El portátil del usuario es híbrido (AMD Radeon 760M muestra la pantalla + NVIDIA RTX 3050). GStreamer
  elegía `nvh264dec` (NVDEC) por rango; ahora se prefiere VA-API (en la AMD) bajando el rango de nvcodec.
  Si VA-API fallara: probar `LIBVA_DRIVER_NAME=radeonsi`.
- Medidas (release, "Todas" 8 canales SD, 5 min): CPU ~16,5 % de un núcleo, AMD gfx ~43 % con la ventana visible
  (~8 % / ~8 % sin dibujar), 268 MB RAM, vah264dec, fps estables (15 o 7 según la config del canal).
  Con 7 HD + 1 SD: CPU ~22 %, gfx ~44 %. `vcn_busy_percent` es instantáneo (0/95 %), no sirve como media.
- Ojo al medir: la `gui.toml` real del usuario puede forzar HD; para medir SD usar `DVRCTL_CONFIG_DIR` temporal.
- **La GUI guarda la sesión al cerrar**: cualquier prueba automatizada debe usar `DVRCTL_CONFIG_DIR` temporal
  (copia de devices.toml; las claves salen del keyring por nombre) para no pisar la `gui.toml` del usuario.
- Reconexión: nunca reintentar con error de autenticación (Dahua bloquea la cuenta). Cada reintento repite
  el plan original (stream pedido y luego el alternativo). Fallos simulados: `DVRCTL_GUI_TEST_SOURCE=corte|congela`.
- Empaquetado: `packaging/io.github.dvrctl.Gui.desktop` y `packaging/install.fish` (instala en ~/.local).
- Hitos Fase 3: 3a ventana+árbol+canal, 3b cuadrícula/layouts/calidad HD-SD (3 = 1 grande + 2; "Todas" = todos los
  canales de todos los equipos; maximizar → principal), 3c añadir/buscar, 3d reconexión y sesión.
  Commit al terminar cada hito. Fase 3 completa (3a–3d).

# dvrctl

Herramienta ligera para Linux que reemplaza a **SmartPSS / ConfigTool** de Dahua para ver y gestionar
DVR, NVR y cámaras Dahua: una CLI (`dvrctl`) y una interfaz gráfica (`dvrctl-gui`, GTK4 + GStreamer),
escritas en Rust.

- Busca equipos en la red (puertos + ONVIF), los guarda y guarda las claves en el keyring del sistema.
- Ve los canales en cuadrícula (1 a 16 o todos), con calidad SD/HD, reconexión automática y
  decodificación por hardware (VA-API).
- **P2P por número de serie**, como SmartPSS/DMSS: entra a un equipo desde fuera de casa sin abrir
  puertos ni tener IP pública.
- Audio por celda (una a la vez), fijar IP por la API CGI y generar la configuración de go2rtc.

![Cuadrícula de 4 canales](docs/img/cuadricula.png)

![Celda maximizada con audio](docs/img/maximizada.png)

*(Capturas con el patrón de prueba `DVRCTL_GUI_TEST_SOURCE=1`, sin cámaras reales.)*

> Proyecto independiente, sin relación con Dahua Technology. Probado con grabadores Dahua XVR; otros
> modelos con la misma API CGI deberían funcionar.

## Instalación

### Arch Linux / CachyOS (paquete con PKGBUILD)

```fish
sudo pacman -S --needed base-devel rust
git clone https://github.com/kelpiedeoz96/dvrctl
cd dvrctl
fish packaging/arch/build-pkg.fish -si
```

`build-pkg.fish` empaqueta el último commit con `git archive`, lo compila con `makepkg` (pasa los tests,
que solo usan servidores falsos en `127.0.0.1`) y con `-si` lo instala con pacman, junto con sus
dependencias (GTK4, GStreamer y plugins). Recomendados: `gst-plugin-va` y `mesa` (decodificación por
hardware), `gst-plugin-pipewire` (audio) y `mpv` (para `dvrctl view`).

### Sin paquete (en `~/.local`)

```fish
sudo pacman -S --needed gtk4 gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad \
    gst-libav gst-plugin-gtk4 gst-plugin-va mesa mpv
fish packaging/install.fish
```

Instala `dvrctl` y `dvrctl-gui` en `~/.local/bin` y el lanzador «dvrctl» en el menú de aplicaciones.
`fish packaging/install.fish --quitar` lo desinstala (sin tocar tu configuración ni tus claves).

Solo la CLI: `cargo install --path crates/dvrctl-cli` (no necesita GTK).

## Uso rápido

```fish
dvrctl scan                                     # equipos en tu red
dvrctl add 192.168.1.108 --user admin           # pide la clave; detecta canales y número de serie
dvrctl add-p2p ABC0123456789XY --user admin     # o solo por número de serie (P2P)
dvrctl view dvr-108                             # canales en mpv (silenciado; --audio para sonido)
dvrctl-gui                                      # interfaz gráfica
```

## CLI

| Comando | Qué hace |
|---|---|
| `dvrctl scan [red]` | Busca equipos: puertos 554/37777 + ONVIF WS-Discovery. Autodetecta tu red. |
| `dvrctl add <ip> --user admin` | Pide la clave sin eco, la guarda en el keyring, detecta modelo, canales y número de serie (para P2P). `--connect auto\|local\|p2p`. |
| `dvrctl add-p2p <SN> --user admin` | Añade un equipo solo con su número de serie, por P2P (sin IP ni puertos abiertos). |
| `dvrctl list` / `dvrctl remove <equipo>` | Lista / quita equipos guardados (y su clave). |
| `dvrctl set-ip <equipo> --new-ip X --gateway Y` | IP fija por la API CGI. **Sin `--yes` solo muestra lo que haría.** |
| `dvrctl urls [equipo]` | URLs RTSP de todos los canales (¡incluyen la clave!). |
| `dvrctl view [equipo]` | Abre los canales en mpv, en cuadrícula, **silenciado** (`m` en mpv activa el sonido). `--audio` abre con sonido (en cuadrícula mezcla los canales que traen audio). |
| `dvrctl streams [equipo]` | Qué lleva cada canal (códec de video y si trae audio) en el principal y en el substream, con el nombre del canal. Solo lectura (RTSP `DESCRIBE`). |
| `dvrctl go2rtc [--out RUTA]` | Genera `go2rtc.yaml` (permisos 600, copia `.bak` al sobrescribir). |
| `dvrctl tunnel <equipo\|SN> [--relay\|--direct]` | Túnel P2P por número de serie (como SmartPSS, sin abrir puertos): HTTP y RTSP del equipo en puertos de `127.0.0.1`. Por el túnel, RTSP solo por TCP. |

## Interfaz gráfica

- Árbol de equipos y canales a la izquierda: doble clic abre un canal; también se puede arrastrar
  a una celda. Clic derecho en un equipo: **Editar…** / **Quitar**.
- Cuadrícula con layouts 1, 2, 3 (grande + 2), 4, 9, 16 y «Todas». Doble clic (o Esc) maximiza y
  restaura una celda.
- Calidad global **Auto / SD / HD** (Auto = SD en la cuadrícula, HD al maximizar) y por celda
  (botón SD/HD de la esquina). Si un stream no existe se usa el otro y se avisa en la celda.
- Cada celda muestra nombre y estado, y **reconecta sola** (2, 4, 8, 16, 30 s…) si el stream se
  cae, termina o se congela 10 s. Con usuario/clave incorrectos **no reintenta**, para no bloquear
  la cuenta del equipo.
- **Añadir dispositivo** (local o remoto, por IP o dominio, con «Probar conexión») y **Buscar en
  la red** (escaneo + ONVIF).
- Al cerrar se guardan layout, canales abiertos, calidades y tamaño de ventana; al abrir se
  restauran.
- Decodificación por hardware con VA-API (en portátiles híbridos, en la GPU que dibuja la
  pantalla). `DVRCTL_GUI_DECODER=nv|sw` fuerza NVDEC o software.

## Conexión P2P (fuera de casa)

Cada equipo tiene un modo de conexión (`connect` en `devices.toml`):

- **local**: siempre por su IP o dominio.
- **p2p**: siempre por número de serie, a través de la nube de Dahua (como SmartPSS/DMSS).
- **auto** (por defecto si hay número de serie): prueba la IP 1,5 s; si responde, comprueba **sin
  enviar la clave** que su número de serie es el guardado (Dahua lo pone en el realm del digest,
  `Login to <SN>`). Si la IP no responde o hay otro equipo con esa IP (otra red), va por P2P y nunca
  le manda la clave a ese otro equipo. La CLI y la GUI dicen por qué eligieron cada camino
  («IP no responde», «SN distinto»…).

`dvrctl add` lee el número de serie solo, así que basta con añadir el equipo una vez en casa: fuera,
`dvrctl view` y `dvrctl urls` entran por P2P sin hacer nada más. Por P2P las URLs apuntan a un túnel
en `127.0.0.1` que solo existe mientras el comando sigue abierto. `go2rtc` y `set-ip` solo funcionan
con IP/dominio.

En la GUI, el diálogo Añadir/Editar tiene **Número de serie (P2P)** y **Conexión** (con P2P el host
puede quedar vacío; «Probar conexión» va por el mismo camino que el video y rellena el número de serie).
El árbol muestra junto a cada equipo cómo se llega (`Local · SN verificado`, `P2P relay · IP no
responde`…; el motivo completo en el tooltip). Un túnel por equipo, compartido por sus canales; si se
cae, se reabre con el mismo backoff que los streams, y en `auto` cada reconexión vuelve a comprobar
IP y número de serie antes de usar la IP.

## Audio en la GUI

Las celdas cuyo canal trae audio muestran un **altavoz** (y al lado el volumen, 0–150 %); las demás no.
Todo empieza **silenciado**. Solo suena una celda a la vez, como en SmartPSS: activar una silencia la que
sonaba. El botón está en la propia celda, así que también funciona con la celda maximizada.

Qué canales traen audio se averigua solo (RTSP `DESCRIBE`, solo lectura, una consulta tras otra) al abrir
el canal, también por P2P. Si el audio solo va en el principal (lo normal en Dahua: el substream no lo
lleva), al activar el sonido esa celda pasa a **HD mientras suene**, con el aviso «HD por el audio» en la
celda, y vuelve a SD al silenciarla. No se cambia nada en el equipo: si quieres audio también en el
substream, actívalo en la configuración del DVR (Cámara → Codificación → Sub stream → Audio).

El volumen y qué canal sonaba se guardan por canal en `gui.toml`.

## Dónde se guarda cada cosa

| Archivo | Contenido |
|---|---|
| `~/.config/dvrctl/devices.toml` | Equipos (sin claves): host, puertos, número de serie y modo de conexión. |
| keyring del sistema (Secret Service) | Claves. Si no hay keyring: `~/.config/dvrctl/credentials.toml` con permisos 600, y se avisa. |
| `~/.config/dvrctl/gui.toml` | Preferencias y sesión de la GUI (sin claves), con el volumen por canal. |

## Seguridad

- Las claves nunca se escriben en texto plano en el repo ni en logs; a GStreamer y a mpv no se les
  pasan en la línea de comandos.
- Con equipos remotos la clave viaja con digest, pero **el video RTSP va sin cifrar**: mejor por VPN
  (WireGuard, Tailscale).
- Por P2P el túnel solo escucha en `127.0.0.1`. El video pasa por los servidores de Dahua (relay) o
  directo entre redes, igual que con SmartPSS: tampoco va cifrado. En modo `auto` nunca se envía la clave
  a una IP cuyo número de serie no coincide con el guardado.
- `set-ip` sin `--yes` es una simulación; con `--yes` comprueba antes gateway, máscara y conflictos de IP.

## Problemas conocidos

- **mpv en Hyprland** (`dvrctl view`): ventana vacía con `wp_color_manager_v1#26: error 1: CM Surface
  already exists` y `VK_ERROR_SURFACE_LOST_KHR`. Se arregla usando OpenGL en vez de Vulkan, en
  `~/.config/mpv/mpv.conf`:

  ```
  vo=gpu
  gpu-api=opengl
  ```
- **P2P recién cerrado**: tras cerrar un túnel (o la GUI), el equipo tarda unos segundos en aceptar otro;
  el primer intento puede fallar y el siguiente reintento entra solo.
- **`Gdk-WARNING: gdk_frame_timings_presented() called on discarded frame`** al abrir la GUI (visto en
  Hyprland con GTK 4.24): lo emite GTK por dentro, cuando el compositor confirma la presentación de un
  cuadro que GTK ya había descartado de su historial. dvrctl no toca el reloj de cuadros; es inofensivo.
- **Firmware sin número de serie en el realm**: en modo `auto` iría siempre por P2P (no puede comprobar
  que la IP es el mismo equipo). Para ese equipo usa `--connect local`.

## Depuración de la GUI

| Variable | Efecto |
|---|---|
| `DVRCTL_GUI_STATS=1` | fps, decodificador, bloques de audio y cambios de estado por celda. |
| `DVRCTL_GUI_OPEN=dvr-108:1,dvr-109:2` | Abre esos canales al arrancar. |
| `DVRCTL_GUI_TEST_SOURCE=1` | Patrón de prueba local en vez de cámaras (`hd-falla`, `corte`, `congela` simulan fallos). |
| `DVRCTL_GUI_SCRIPT="5:max 0; 15:restaurar; 30:salir"` | Acciones temporizadas para probar sin clics (también `sonido 0 on\|off`, `volumen 0 60`, `captura ruta.png`). |
| `DVRCTL_CONFIG_DIR=/otra/ruta` | Usa otra carpeta de configuración (para pruebas). |

## Desarrollo

```fish
cargo test --workspace
cargo clippy --workspace --all-targets
```

Los tests usan un servidor Dahua falso, un respondedor ONVIF falso y una nube P2P falsa en
`127.0.0.1`: nunca tocan equipos reales, easy4ipcloud.com, el keyring real ni `~/.config/dvrctl`.

`DVRCTL_P2P_DEBUG=1` muestra el protocolo P2P en stderr (cabeceras, nunca el contenido del tráfico).

## Créditos

El protocolo P2P de Dahua (`crates/dvrctl-core/src/p2p/`) está portado de
[dh-p2p](https://github.com/khoanguyen-3fc/dh-p2p) de khoanguyen-3fc, licencia MIT
(texto completo en `crates/dvrctl-core/src/p2p/LICENSE-dh-p2p`). Gracias por documentar el protocolo.

## Licencia

[MIT](LICENSE). El código portado de dh-p2p conserva su aviso MIT en
`crates/dvrctl-core/src/p2p/LICENSE-dh-p2p`.

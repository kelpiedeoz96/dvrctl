#!/usr/bin/env fish
# Instala dvrctl (CLI) y dvrctl-gui en ~/.local/bin y el lanzador en el menú de aplicaciones.
# Uso:  fish packaging/install.fish            instalar / actualizar
#       fish packaging/install.fish --quitar   desinstalar (no toca tu configuración ni tus claves)

set -l bin ~/.local/bin
set -l apps ~/.local/share/applications
set -l desktop io.github.dvrctl.Gui.desktop

if contains -- --quitar $argv
    rm -fv $bin/dvrctl $bin/dvrctl-gui $apps/$desktop
    echo "Desinstalado. Tu configuración sigue en ~/.config/dvrctl y las claves en el keyring."
    exit 0
end

# Paquetes que necesita la GUI (la CLI solo necesita mpv para `dvrctl view`).
set -l deps gtk4 gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad gst-libav \
    gst-plugin-gtk4 gst-plugin-va mesa mpv
set -l missing (pacman -T $deps)
if test -n "$missing"
    echo "Faltan paquetes. Instálalos con:"
    echo "  sudo pacman -S --needed $missing"
    exit 1
end

set -l root (path resolve (status dirname)/..)
cd $root; or exit 1
cargo build --release -p dvrctl-cli -p dvrctl-gui; or exit 1

install -Dm755 target/release/dvrctl $bin/dvrctl; or exit 1
install -Dm755 target/release/dvrctl-gui $bin/dvrctl-gui; or exit 1
mkdir -p $apps
# Ruta absoluta en Exec: el lanzador del escritorio no siempre tiene ~/.local/bin en el PATH.
sed "s|^Exec=.*|Exec=$bin/dvrctl-gui|" packaging/$desktop >$apps/$desktop; or exit 1
command -q update-desktop-database; and update-desktop-database $apps 2>/dev/null

echo "Instalado: $bin/dvrctl, $bin/dvrctl-gui y el lanzador «dvrctl» en el menú."
if not contains $bin $PATH
    echo "Nota: $bin no está en tu PATH. Añádelo con:  fish_add_path $bin"
end

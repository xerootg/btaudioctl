#!/usr/bin/env bash
# Build the aptX Adaptive codec plugin for PipeWire (AKS-Logic/aptx-adaptive-linux,
# MIT, clean-room Rust encoder) against PipeWire 1.6 and install it for the
# current user only. No sudo. Nothing is restarted.
#
#   install-user-plugin.sh              build + install (safe to re-run)
#   install-user-plugin.sh --uninstall  remove the plugin and every drop-in it wrote
#
# What it installs:
#   ~/.local/lib/spa-0.2/bluez5/libspa-codec-bluez5-aptx.so
#       The plugin, in PipeWire's "aptx" plugin slot: it exports aptX Adaptive
#       and passes the stock aptX / aptX HD / aptX-LL codecs through unchanged.
#   ~/.config/systemd/user/{wireplumber,pipewire}.service.d/aptx-adaptive.conf
#       SPA_PLUGIN_DIR puts the user dir in front of the system one, plus the
#       plugin's tuning (APTX_ADAPTIVE_*). APTX_ADAPTIVE_THREE_PROFILES is set
#       only when the system libspa-bluez5.so is the patched overlay build
#       (contrib/aptx-adaptive/build-system-overlay.sh); on a stock PipeWire the
#       plugin borrows the aptX HD / aptX codec ids and offers two profiles
#       (adaptive, low latency) instead of three (+ HQ).
#   ~/.local/share/wireplumber/scripts/aptx-linux/aptx-adaptive-guard.lua
#   ~/.config/wireplumber/wireplumber.conf.d/90-aptx-adaptive-guard.conf
#       Upstream's guard: if a headset that has aptX Adaptive configures the real
#       aptX HD under the borrowed id, re-select the profile once. Inert on
#       headsets without real aptX HD / aptX endpoints.
#
# Afterwards WirePlumber's bluez5.codecs list (if you have one) must include
# aptx_adaptive, aptx_adaptive_ll and aptx_adaptive_hq: `btaudioctl doctor`
# reports it and `btaudioctl doctor --fix` writes it.
#
# Env: APTX_PLUGIN_WORK (build dir, default <repo>/target/aptx-plugin),
#      APTX_THREE_PROFILES=auto|on|off (default auto), APTX_ADAPTIVE_ST0=1|0
#      (default 1: source-timed transport, right for the Bose QC Ultra; try 0
#      for a headset that plays static), APTX_RUST_TOOLCHAIN (e.g. 1.100.1).
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# Build dir: <repo>/target when run from a checkout, else (installed under
# /usr/share/btaudioctl) the user cache.
repo_root=$(cd "$here/../.." && pwd)
if [ -n "${APTX_PLUGIN_WORK:-}" ]; then
	work=$APTX_PLUGIN_WORK
elif [ -w "$repo_root" ] && [ -f "$repo_root/Cargo.toml" ]; then
	work=$repo_root/target/aptx-plugin
else
	work=${XDG_CACHE_HOME:-$HOME/.cache}/btaudioctl/aptx-plugin
fi
upstream=https://github.com/AKS-Logic/aptx-adaptive-linux
# Pinned: the patches below are written against this commit, in this order.
commit=f21ecec771c5b415b959c67e93aa5ed9f91ab7c7
patches=(
	"$here/patches/aptx-adaptive-linux-pipewire-1.6-abi.patch" # PipeWire 1.6 codec ABI
	"$here/patches/aptx-adaptive-linux-abr.patch"              # proactive adaptation, max level, TTP knobs
)

config_home=${XDG_CONFIG_HOME:-$HOME/.config}
data_home=${XDG_DATA_HOME:-$HOME/.local/share}
plugindir=$HOME/.local/lib/spa-0.2
dest=$plugindir/bluez5/libspa-codec-bluez5-aptx.so
units=(wireplumber.service pipewire.service)
guard_script=$data_home/wireplumber/scripts/aptx-linux/aptx-adaptive-guard.lua
guard_conf=$config_home/wireplumber/wireplumber.conf.d/90-aptx-adaptive-guard.conf

log() { printf '\033[1m== %s\033[0m\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }
remove() { if [[ -e $1 ]]; then rm -f "$1"; echo "removed $1"; fi; }
rmdir_empty() { local d; for d in "$@"; do [[ -d $d ]] && rmdir "$d" 2>/dev/null && echo "removed empty $d"; done; return 0; }

case ${1-} in
--uninstall)
	remove "$dest"
	for u in "${units[@]}"; do remove "$config_home/systemd/user/$u.d/aptx-adaptive.conf"; done
	remove "$guard_script"
	remove "$guard_conf"
	rmdir_empty "$plugindir/bluez5" "$plugindir" "$(dirname "$guard_script")" \
		"$config_home/systemd/user/wireplumber.service.d" "$config_home/systemd/user/pipewire.service.d"
	systemctl --user daemon-reload
	echo "unloaded on the next restart: systemctl --user restart wireplumber pipewire (not during a call)"
	exit 0
	;;
"") ;;
*) echo "usage: $0 [--uninstall]" >&2; exit 2 ;;
esac

for t in git cargo pkg-config patch; do
	command -v "$t" >/dev/null || die "need $t"
done
sysdir=$(pkg-config --variable=plugindir libspa-0.2) || die "libspa-0.2-dev is not installed (pkg-config can't find libspa-0.2)"
[[ -n $sysdir ]] || die "pkg-config returned an empty plugindir for libspa-0.2"
[[ -e $sysdir/bluez5/libspa-codec-bluez5-aptx.so ]] ||
	echo "warning: $sysdir has no stock aptX plugin; aptX / aptX HD stay unavailable" >&2

# ------------------------------------------------------------- source + patch --
log "upstream $upstream @ ${commit:0:12}"
mkdir -p "$work"
if [[ ! -d $work/src/.git ]]; then
	git clone -q "$upstream" "$work/src"
fi
git -C "$work/src" cat-file -e "$commit^{commit}" 2>/dev/null || git -C "$work/src" fetch -q origin
git -C "$work/src" checkout -q --detach "$commit"
git -C "$work/src" reset -q --hard
git -C "$work/src" clean -qfd
for p in "${patches[@]}"; do
	log "applying $(basename "$p")"
	patch -d "$work/src" -p1 --forward --silent < "$p" || die "$(basename "$p") failed to apply"
done

# ------------------------------------------------------------------ toolchain --
need_rust=$(sed -n 's/^rust-version *= *"\([0-9.]*\)".*/\1/p' "$work/src/Cargo.toml" | head -1)
cargo=(cargo)
if [[ -n ${APTX_RUST_TOOLCHAIN:-} ]]; then
	cargo=(cargo "+$APTX_RUST_TOOLCHAIN")
elif [[ -n $need_rust ]]; then
	have=$(rustc --version | awk '{print $2}')
	if [[ $(printf '%s\n%s\n' "$need_rust" "$have" | sort -V | head -1) != "$need_rust" ]]; then
		command -v rustup >/dev/null || die "rustc $have is older than the required $need_rust and rustup is not available"
		log "rustc $have < $need_rust: using rustup toolchain stable (installed on demand, default unchanged)"
		rustup toolchain install stable --profile minimal >/dev/null
		cargo=(cargo +stable)
	fi
fi

# ---------------------------------------------------------------------- build --
log "building spa-codec-aptx-adaptive (release) with ${cargo[*]}"
"${cargo[@]}" build --release --manifest-path "$work/src/Cargo.toml" -p spa-codec-aptx-adaptive --quiet
log "running its unit tests"
"${cargo[@]}" test --release --manifest-path "$work/src/Cargo.toml" -p spa-codec-aptx-adaptive --quiet >/dev/null
so=$work/src/target/release/libspa_codec_aptx_adaptive.so
[[ -f $so ]] || die "build produced no $so"

# -------------------------------------------------------------------- install --
# Rename into place: a running WirePlumber keeps the old inode mapped, so a rebuild
# never truncates the library under it. The new build loads on the next restart.
install -Dm644 "$so" "$dest.new"
mv -f "$dest.new" "$dest"
echo "installed $dest"
install -Dm644 "$work/src/wireplumber/aptx-adaptive-guard.lua" "$guard_script"
install -Dm644 "$work/src/wireplumber/90-aptx-adaptive-guard.conf" "$guard_conf"
echo "installed $guard_script"
echo "installed $guard_conf"

three=${APTX_THREE_PROFILES:-auto}
if [[ $three == auto ]]; then
	if grep -q aptx_adaptive_hq "$sysdir/bluez5/libspa-bluez5.so" 2>/dev/null; then three=on; else three=off; fi
fi
st0=${APTX_ADAPTIVE_ST0:-1}
body="[Service]
Environment=\"SPA_PLUGIN_DIR=$plugindir:$sysdir\"
Environment=\"APTX_ADAPTIVE_SLOT=aptx\"
Environment=\"APTX_ADAPTIVE_DEFAULT_MODE=hq\"
Environment=\"APTX_ADAPTIVE_START_LOW=1\"
Environment=\"APTX_ADAPTIVE_HEADROOM_DB=1\"
"
# Presence-only flag upstream: ST0=0 would still enable it, so leave it out instead.
[[ $st0 == 1 ]] && body+="Environment=\"APTX_ADAPTIVE_ST0=1\"
"
[[ $three == on ]] && body+="Environment=\"APTX_ADAPTIVE_THREE_PROFILES=1\"
"
for u in "${units[@]}"; do
	f=$config_home/systemd/user/$u.d/aptx-adaptive.conf
	# A rebuild keeps the settings btaudioctl has saved (timing, overrides, mode, ...).
	if [[ -s $f && -z ${APTX_RESET_CONFIG:-} ]]; then
		echo "kept $f (APTX_RESET_CONFIG=1 rewrites it; btaudioctl aptx edits it)"
		continue
	fi
	mkdir -p "$(dirname "$f")"
	printf '%s' "$body" > "$f"
	echo "wrote $f"
done
systemctl --user daemon-reload

cat <<EOF

Profiles the plugin will offer: $([[ $three == on ]] && echo "HQ, adaptive, low latency (patched system plugin found)" || echo "adaptive, low latency (stock system plugin: no HQ until the overlay .debs are installed)")

Not done by this script, do it when no audio is playing:
  1. make sure bluez5.codecs (if set) lists aptx_adaptive aptx_adaptive_ll aptx_adaptive_hq:
         btaudioctl doctor          # shows it;  btaudioctl doctor --fix  writes it
  2. systemctl --user restart wireplumber pipewire
  3. reconnect the headset, then:  btaudioctl codecs <device>
EOF

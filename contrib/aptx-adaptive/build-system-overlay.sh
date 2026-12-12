#!/usr/bin/env bash
# Rebuild the two Ubuntu-owned files that aptX Adaptive needs patched and wrap
# them as "overlay" .debs:
#
#   libspa-0.2-bluetooth-aptx-adaptive  ->  /usr/lib/<multiarch>/spa-0.2/bluez5/libspa-bluez5.so
#   bluez-aptx-adaptive                 ->  /usr/libexec/bluetooth/bluetoothd
#
# Building needs no sudo. Installing is:   sudo apt install ./out/*.deb
#
# Why overlays instead of editing files in place (the "DKMS problem"):
#   * Each .deb Depends on the EXACT Ubuntu package version it was built from.
#     When Ubuntu ships a new libspa-0.2-bluetooth or bluez, `apt upgrade` keeps
#     that package back and `apt full-upgrade` removes the overlay first. The
#     patched binary can never run against a newer PipeWire/BlueZ by accident.
#   * Each .deb diverts the stock file with dpkg-divert, so the stock copy stays
#     on disk as <file>.distrib and is restored the moment the overlay is removed.
#   * After an Ubuntu update, re-run this script: it fetches the source package
#     matching what is now installed, re-applies the patches and rebuilds.
#
# Inputs:  patches/pipewire-*.patch, patches/bluez-*.patch (next to this script)
# Outputs: $APTX_OVERLAY_WORK/out/*.deb (+ SHA256SUMS); default work dir is
#          <repo>/target/aptx-overlay (gitignored).
#
# Build dependencies are taken from the installed -dev packages where present;
# any missing ones are downloaded with `apt-get download` and unpacked into a
# private prefix, never installed. meson comes from a throwaway venv if absent.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# Work dir: <repo>/target when run from a checkout, else (installed under
# /usr/share/btaudioctl) the user cache.
repo_root=$(cd "$here/../.." && pwd)
if [ -n "${APTX_OVERLAY_WORK:-}" ]; then
	work=$APTX_OVERLAY_WORK
elif [ -w "$repo_root" ] && [ -f "$repo_root/Cargo.toml" ]; then
	work=$repo_root/target/aptx-overlay
else
	work=${XDG_CACHE_HOME:-$HOME/.cache}/btaudioctl/aptx-overlay
fi
out=$work/out
rev=${APTX_OVERLAY_REV:-1}            # bump when the patches change
mirror=${APTX_OVERLAY_MIRROR:-http://archive.ubuntu.com/ubuntu}
jobs=${JOBS:-$(nproc)}

log() { printf '\033[1m== %s\033[0m\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

for t in dpkg-query dpkg-source dpkg-deb dpkg-architecture dpkg-buildflags apt-get \
         curl ninja gcc make pkg-config python3 strip patch readelf sha256sum; do
	command -v "$t" >/dev/null ||
		die "need $t (sudo apt install dpkg-dev ninja-build build-essential pkg-config curl)"
done

arch=$(dpkg --print-architecture)
multiarch=$(dpkg-architecture -qDEB_HOST_MULTIARCH)
spa_pkg=libspa-0.2-bluetooth
btd_pkg=bluez
spa_file=/usr/lib/$multiarch/spa-0.2/bluez5/libspa-bluez5.so
btd_file=/usr/libexec/bluetooth/bluetoothd

pkg_field() { dpkg-query -W -f="\${$2}" "$1" 2>/dev/null; }
spa_ver=$(pkg_field $spa_pkg Version) || die "$spa_pkg is not installed"
btd_ver=$(pkg_field $btd_pkg Version) || die "$btd_pkg is not installed"
spa_src=$(pkg_field $spa_pkg source:Package)
btd_src=$(pkg_field $btd_pkg source:Package)
spa_src_ver=$(pkg_field $spa_pkg source:Version)
btd_src_ver=$(pkg_field $btd_pkg source:Version)
[[ -e $spa_file.distrib ]] && spa_stock=$spa_file.distrib || spa_stock=$spa_file
[[ -e $btd_file.distrib ]] && btd_stock=$btd_file.distrib || btd_stock=$btd_file

mkdir -p "$work" "$out"
log "$spa_pkg $spa_ver (source $spa_src $spa_src_ver), $btd_pkg $btd_ver (source $btd_src $btd_src_ver), $arch"

# ---------------------------------------------------------------- sources --
# Fetch an Ubuntu source package (dsc + tarballs) for exactly one version and
# unpack it with its distro patches applied. Uses deb-src via apt if enabled,
# the archive pool otherwise.
fetch_source() { # <source name> <source version> <dir>
	local name=$1 ver=$2 dir=$3 pool noepoch
	noepoch=${ver#*:}
	mkdir -p "$dir"
	if [[ -f $dir/${name}_${noepoch}.dsc && -d $dir/src ]]; then
		log "$name $ver: already fetched"
		return
	fi
	log "$name $ver: fetching source package"
	rm -rf "$dir/src"
	(
		cd "$dir"
		if ! apt-get source --download-only -q "$name=$ver" >/dev/null 2>&1; then
			pool=$mirror/pool/main/${name:0:1}/$name
			curl -sSfLO "$pool/${name}_${noepoch}.dsc"
			awk '/^Files:/{f=1;next} /^[^ ]/{f=0} f{print $3}' "${name}_${noepoch}.dsc" |
				while read -r f; do [[ -f $f ]] || curl -sSfLO "$pool/$f"; done
		fi
		awk '/^Checksums-Sha256:/{f=1;next} /^[^ ]/{f=0} f{print $1"  "$3}' \
			"${name}_${noepoch}.dsc" | sha256sum --check --quiet
		dpkg-source -x "${name}_${noepoch}.dsc" src >/dev/null
	)
}

# ------------------------------------------------------- build deps (no sudo) --
# pkg-config module -> Ubuntu -dev package. Installed ones are used as-is;
# missing ones are downloaded and unpacked under $devroot.
devroot=$work/devroot
export PKG_CONFIG_PATH=$devroot/usr/lib/$multiarch/pkgconfig:$devroot/usr/share/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}
need_dev() { # module package
	local mod=$1 pkg=$2
	pkg-config --exists "$mod" 2>/dev/null && return
	log "build dep $mod: unpacking $pkg (not installed; nothing is installed system-wide)"
	mkdir -p "$work/debs" "$devroot"
	( cd "$work/debs" && apt-get download "$pkg" >/dev/null 2>&1 ) ||
		die "apt-get download $pkg failed (is the apt cache up to date? sudo apt update)"
	dpkg-deb -x "$work/debs/${pkg}_"*.deb "$devroot"
	# .pc files: point at the unpacked tree instead of /usr
	local pc
	for pc in "$devroot/usr/lib/$multiarch/pkgconfig/"*.pc "$devroot/usr/share/pkgconfig/"*.pc; do
		[[ -f $pc ]] || continue
		sed -i -e "s|^prefix=/usr\$|prefix=$devroot/usr|" \
			-e "s|^prefix=\${pcfiledir}/../../..\$|prefix=$devroot/usr|" \
			-e "s|^includedir=/usr/include|includedir=$devroot/usr/include|" \
			-e "s|^libdir=/usr/lib/$multiarch|libdir=$devroot/usr/lib/$multiarch|" "$pc"
	done
	# .so dev symlinks point at sonames that live in the real /usr/lib
	local l t
	for l in "$devroot/usr/lib/$multiarch/"*.so; do
		[[ -L $l ]] || continue
		t=$(readlink "$l")
		[[ -e $l ]] && continue
		if [[ -e /usr/lib/$multiarch/$t ]]; then ln -sfn "/usr/lib/$multiarch/$t" "$l"
		else rm -f "$l"; fi   # no runtime lib installed: fall back to the static .a
	done
	pkg-config --exists "$mod" || die "$mod still not found after unpacking $pkg"
}

# PipeWire bluez5 SPA plugin (what Ubuntu's own build enables for it)
need_dev dbus-1 libdbus-1-dev
need_dev glib-2.0 libglib2.0-dev
need_dev gio-unix-2.0 libglib2.0-dev
need_dev bluez libbluetooth-dev
need_dev libspa-0.2 libspa-0.2-dev
need_dev sbc libsbc-dev
need_dev libusb-1.0 libusb-1.0-0-dev
need_dev ModemManager modemmanager-dev
need_dev mm-glib libmm-glib-dev
# bluetoothd (plugins Ubuntu compiles in: sixaxis, midi, hostname, autopair, policy, health, nfc)
need_dev libudev libudev-dev
need_dev libsystemd libsystemd-dev
need_dev libelf libelf-dev
need_dev libdw libdw-dev
need_dev ell libell-dev
need_dev alsa libasound2-dev

if command -v meson >/dev/null; then
	meson=meson
else
	meson=$work/mesonenv/bin/meson
	if [[ ! -x $meson ]]; then
		log "meson: not installed, creating a throwaway venv"
		python3 -m venv "$work/mesonenv"
		"$work/mesonenv/bin/pip" install -q meson
	fi
fi

# ------------------------------------------------------------------ pipewire --
fetch_source "$spa_src" "$spa_src_ver" "$work/pipewire"
pw=$work/pipewire/src
pw_patch=$(ls "$here"/patches/pipewire-*.patch | head -1)
log "pipewire: applying $(basename "$pw_patch")"
patch -d "$pw" -p1 --forward --silent < "$pw_patch" ||
	die "the PipeWire patch no longer applies to $spa_src $spa_src_ver; it needs a rebase (see README.md)"

log "pipewire: building $spa_file"
CFLAGS=$(dpkg-buildflags --get CFLAGS)
CPPFLAGS=$(dpkg-buildflags --get CPPFLAGS)
LDFLAGS=$(dpkg-buildflags --get LDFLAGS)
export CFLAGS CPPFLAGS LDFLAGS
rm -rf "$pw/_build"
# Only the bluez5 SPA plugin is wanted. Feature flags mirror debian/rules for
# that plugin; everything else is off.
"$meson" setup "$pw/_build" "$pw" --prefix=/usr --libdir="lib/$multiarch" --buildtype=plain \
	-Dauto_features=disabled -Dspa-plugins=enabled -Dsupport=enabled -Daudioconvert=enabled \
	-Dbluez5=enabled -Dbluez5-backend-hsp-native=enabled -Dbluez5-backend-hfp-native=enabled \
	-Dbluez5-backend-native-mm=enabled -Dbluez5-backend-ofono=enabled -Dbluez5-backend-hsphfpd=enabled \
	-Dlibusb=enabled -Ddbus=enabled -Dsession-managers= \
	-Dsystemd-system-service=disabled -Dsystemd-user-service=disabled -Dudev=disabled \
	-Dpipewire-alsa=disabled -Dpipewire-jack=disabled -Dpipewire-v4l2=disabled \
	-Dexamples=disabled -Dtests=disabled -Ddocs=disabled -Dman=disabled -Dgstreamer=disabled \
	-Dlibcamera=disabled -Dsndfile=disabled -Dlibpulse=disabled -Davahi=disabled -Dalsa=disabled \
	-Daudiomixer=disabled -Dcontrol=disabled -Daudiotestsrc=disabled -Dvideotestsrc=disabled \
	-Dvideoconvert=disabled -Dvolume=disabled -Dffmpeg=disabled -Djack=disabled -Dv4l2=disabled \
	-Dvulkan=disabled -Dpw-cat=disabled -Dopus=disabled > "$work/pipewire/meson-setup.log" 2>&1 ||
	{ tail -20 "$work/pipewire/meson-setup.log"; die "meson setup failed (full log: $work/pipewire/meson-setup.log)"; }
grep -q 'Bluetooth audio *: YES' "$work/pipewire/meson-setup.log" || die "meson did not enable Bluetooth audio"
ninja -C "$pw/_build" spa/plugins/bluez5/libspa-bluez5.so > "$work/pipewire/ninja.log" 2>&1 ||
	{ tail -20 "$work/pipewire/ninja.log"; die "ninja failed (full log: $work/pipewire/ninja.log)"; }
spa_built=$work/pipewire/libspa-bluez5.so
strip -o "$spa_built" "$pw/_build/spa/plugins/bluez5/libspa-bluez5.so"
unset CFLAGS CPPFLAGS LDFLAGS

# --------------------------------------------------------------------- bluez --
fetch_source "$btd_src" "$btd_src_ver" "$work/bluez"
bz=$work/bluez/src
bz_patch=$(ls "$here"/patches/bluez-*.patch | head -1)
log "bluez: applying $(basename "$bz_patch")"
patch -d "$bz" -p1 --forward --silent < "$bz_patch" ||
	die "the BlueZ patch no longer applies to $btd_src $btd_src_ver; it needs a rebase (see README.md)"

log "bluez: building $btd_file"
CFLAGS="$(dpkg-buildflags --get CFLAGS) -DFIRMWARE_DIR=/lib/firmware"
CPPFLAGS="$(dpkg-buildflags --get CPPFLAGS) -I$devroot/usr/include"
LDFLAGS="$(dpkg-buildflags --get LDFLAGS) -L$devroot/usr/lib/$multiarch"
export CFLAGS CPPFLAGS LDFLAGS
# Same daemon features as debian/rules; the separate tools/daemons (obexd,
# meshd, bluetoothctl, cups, ...) are not built because they are not replaced.
(
	cd "$bz"
	./configure --prefix=/usr --libexecdir=/usr/libexec --sysconfdir=/etc --localstatedir=/var \
		--with-dbusconfdir=/usr/share --with-udevdir=/usr/lib/udev \
		--with-systemdsystemunitdir=/usr/lib/systemd/system --with-systemduserunitdir=/usr/lib/systemd/user \
		--enable-static --enable-external-ell --enable-udev --enable-backtrace --enable-debug \
		--enable-threads --enable-experimental --enable-health --enable-nfc --enable-sixaxis \
		--enable-midi --enable-library --enable-datafiles --enable-systemd --enable-deprecated \
		--disable-cups --disable-mesh --disable-obex --disable-tools --disable-monitor \
		--disable-client --disable-testing --disable-manpages --disable-hid2hci \
		> "$work/bluez/configure.log" 2>&1 ||
		{ tail -20 "$work/bluez/configure.log"; die "bluez configure failed (full log: $work/bluez/configure.log)"; }
	make src/builtin.h > "$work/bluez/make.log" 2>&1
	make -j"$jobs" src/bluetoothd >> "$work/bluez/make.log" 2>&1 ||
		{ tail -20 "$work/bluez/make.log"; die "bluez make failed (full log: $work/bluez/make.log)"; }
)
btd_built=$work/bluez/bluetoothd
strip -o "$btd_built" "$bz/src/bluetoothd"
unset CFLAGS CPPFLAGS LDFLAGS

# ----------------------------------------------------------------- checks --
needed() { readelf -d "$1" | awk '/NEEDED/{print $5}' | tr -d '[]' | sort; }
check_built() { # built stock marker label
	local built=$1 stock=$2 marker=$3 label=$4
	grep -q "$marker" "$built" || die "$label: built file lacks the expected marker '$marker'"
	grep -q "$marker" "$stock" && die "$label: the stock file already contains '$marker'?"
	if ! diff <(needed "$stock") <(needed "$built") >/dev/null; then
		echo "warning: $label links a different set of shared libraries than the stock file:" >&2
		diff <(needed "$stock") <(needed "$built") >&2 || true
	fi
	ldd "$built" | grep -q "$work" && die "$label: links a library from the build tree"
	log "$label: OK ($(stat -c%s "$built") bytes, stock $(stat -c%s "$stock"))"
}
check_built "$spa_built" "$spa_stock" aptx_adaptive_hq "libspa-bluez5.so"
check_built "$btd_built" "$btd_stock" "Restored previous configuration" "bluetoothd"

# ---------------------------------------------------------------- packages --
make_overlay() { # name version depends file built summary restart-hint
	local name=$1 ver=$2 dep=$3 file=$4 built=$5 summary=$6 hint=$7
	local root=$work/pkg/$name
	rm -rf "$root"
	mkdir -p "$root/DEBIAN" "$root$(dirname "$file")"
	install -m755 "$built" "$root$file"
	cat > "$root/DEBIAN/control" <<-EOF
	Package: $name
	Version: $ver
	Architecture: $arch
	Maintainer: btaudioctl local overlay <nobody@localhost>
	Depends: $dep
	Section: sound
	Priority: optional
	Description: $summary
	 Local overlay built by btaudioctl's contrib/aptx-adaptive/build-system-overlay.sh
	 from the Ubuntu source package, plus the aptX Adaptive patches in that directory.
	 .
	 It diverts the stock file to $file.distrib and depends on the exact
	 Ubuntu package version it was built from, so an Ubuntu update of that package
	 holds it back (apt upgrade) or removes this overlay first (apt full-upgrade)
	 instead of mixing versions. Rebuild and reinstall after such an update.
	EOF
	cat > "$root/DEBIAN/preinst" <<-EOF
	#!/bin/sh
	set -e
	case "\$1" in
	install|upgrade)
		dpkg-divert --package $name --add --rename --divert $file.distrib $file
		;;
	esac
	EOF
	cat > "$root/DEBIAN/postrm" <<-EOF
	#!/bin/sh
	set -e
	case "\$1" in
	remove|abort-install|disappear)
		dpkg-divert --package $name --remove --rename --divert $file.distrib $file
		;;
	esac
	EOF
	cat > "$root/DEBIAN/postinst" <<-EOF
	#!/bin/sh
	set -e
	echo "$name: $file is now the patched build (stock copy at $file.distrib)."
	echo "Nothing was restarted. When no audio is playing, run:"
	echo "    $hint"
	EOF
	chmod 755 "$root/DEBIAN/preinst" "$root/DEBIAN/postrm" "$root/DEBIAN/postinst"
	local deb=$out/${name}_${ver//:/%3a}_${arch}.deb
	rm -f "$deb"
	dpkg-deb --root-owner-group --build "$root" "$deb" >/dev/null
	echo "$deb"
}

log "packaging"
rm -f "$out"/*.deb "$out/SHA256SUMS"
make_overlay libspa-0.2-bluetooth-aptx-adaptive "$spa_ver+aptx$rev" "$spa_pkg (= $spa_ver)" \
	"$spa_file" "$spa_built" "PipeWire bluez5 SPA plugin with aptX Adaptive codec ids (local overlay)" \
	"systemctl --user restart wireplumber pipewire   # then reconnect the headset"
make_overlay bluez-aptx-adaptive "$btd_ver+aptx$rev" "$btd_pkg (= $btd_ver)" \
	"$btd_file" "$btd_built" "bluetoothd with AVDTP abort/reconfiguration fixes for aptX Adaptive (local overlay)" \
	"sudo systemctl restart bluetooth   # then reconnect the headset"
( cd "$out" && sha256sum ./*.deb > SHA256SUMS )

cat <<EOF

Built:
$(ls -1 "$out"/*.deb | sed 's/^/  /')

Install (not during a call; nothing restarts by itself):
  sudo apt install $out/*.deb
Then, with no audio playing:
  sudo systemctl restart bluetooth
  systemctl --user restart wireplumber pipewire
and reconnect the headset.

Remove (restores the stock files):
  sudo apt remove libspa-0.2-bluetooth-aptx-adaptive bluez-aptx-adaptive
EOF

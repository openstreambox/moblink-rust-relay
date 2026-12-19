#!/bin/sh
# Packs a built moblink-lend binary into a .deb.
#
#   packaging/lend/build-deb.sh BINARY ARCHITECTURE OUTPUT_DIRECTORY
#
# The same commit and the same binary give the same package.
set -eu

binary=$1
architecture=$2
output=$3

here=$(cd "$(dirname "$0")" && pwd)
repository=$(cd "$here/../.." && pwd)
SOURCE_DATE_EPOCH=$(git -C "$repository" log -1 --format=%ct)
export SOURCE_DATE_EPOCH
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$repository/Cargo.toml" | head -n 1)
version="$version+git$(date -u -d "@$SOURCE_DATE_EPOCH" +%Y%m%d%H%M).$(git -C "$repository" rev-parse --short=8 HEAD)"

root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
chmod 0755 "$root"
umask 022

install -D -m 0755 "$binary" "$root/usr/bin/moblink-lend"
units=$root/usr/lib/systemd/system
for unit in moblink-lend.service moblink-lend-pause.path moblink-lend-pause.service; do
    install -D -m 0644 "$here/$unit" "$units/$unit"
done
# Enabled by the package itself, so an image build needs no systemctl. Without
# a settings file nothing runs.
mkdir -p "$units/multi-user.target.wants"
ln -s ../moblink-lend.service ../moblink-lend-pause.path "$units/multi-user.target.wants/"
install -D -m 0644 "$here/sysusers.conf" "$root/usr/lib/sysusers.d/moblink-lend.conf"
install -D -m 0644 "$here/settings.example" "$root/usr/share/doc/moblink-lend/settings.example"
install -D -m 0644 "$repository/LICENSE" "$root/usr/share/doc/moblink-lend/copyright"

mkdir "$root/DEBIAN"
for script in postinst prerm postrm; do
    install -m 0755 "$here/$script" "$root/DEBIAN/$script"
done
cat >"$root/DEBIAN/control" <<CONTROL
Package: moblink-lend
Version: $version
Architecture: $architecture
Maintainer: OpenStreamBox <openstreambox@users.noreply.github.com>
Depends: systemd (>= 247), passwd
Section: net
Priority: optional
Installed-Size: $(du -sk --exclude=DEBIAN "$root" | cut -f1)
Homepage: https://github.com/openstreambox/moblink-rust-relay
Description: lends this box's modems to Moblink streams
 Lends chosen modems as extra SRTLA connections to Moblink streamers on the
 local network, never Ethernet or Wi-Fi. Pauses while the box sends its own
 stream and reports per modem whether data really flows.
 .
 Off until it is set up with: moblink-lend setup
CONTROL
find "$root" -exec touch --no-dereference --date="@$SOURCE_DATE_EPOCH" {} +

mkdir -p "$output"
dpkg-deb --root-owner-group --build "$root" "$output/moblink-lend_${version}_$architecture.deb"

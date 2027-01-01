#!/bin/sh
# Cross-build and push `local-control-for-emaldo` (lce) to a target box.
#
#   app/deploy/deploy.sh [ssh-target] [--install]
#
#   ssh-target  default: emaldo-battery (also works against the emulator:
#               ssh -p 10022 root@127.0.0.1 does not use a host key alias, so
#               pass the alias you have for it)
#   --install   run install.sh on the device after the copy
#
# Bridge-role installs that already have a captured identity.json can copy it
# to the device first and pass it to install.sh:
#   scp -q identity.json <ssh-target>:/root/emaldo-local/identity.json
#   ssh <ssh-target> 'chmod 600 /root/emaldo-local/identity.json && /root/emaldo-local/install.sh /root/emaldo-local/identity.json'
set -eu

TARGET=""
INSTALL=0
for a in "$@"; do
    case "$a" in
        --install) INSTALL=1 ;;
        *) TARGET=$a ;;
    esac
done
TARGET=${TARGET:-emaldo-battery}

cd "$(dirname "$0")/.."
cargo build --release --locked --features pendulum --target armv7-unknown-linux-gnueabihf
BIN=target/armv7-unknown-linux-gnueabihf/release/local-control-for-emaldo

ssh "$TARGET" 'mkdir -p /root/emaldo-local/state /root/emaldo-local/logs /root/emaldo-local/backups'
scp -q "$BIN" "$TARGET:/root/emaldo-local/lce.new"
scp -q deploy/install.sh deploy/uninstall.sh deploy/vendor-lockout.sh deploy/lce.service deploy/lce-driver.service "$TARGET:/root/emaldo-local/"
ssh "$TARGET" 'chmod 700 /root/emaldo-local/lce.new /root/emaldo-local/install.sh /root/emaldo-local/uninstall.sh /root/emaldo-local/vendor-lockout.sh'
echo "pushed $(ls -l "$BIN" | awk '{print $5}') bytes to $TARGET"

if [ "$INSTALL" = 1 ]; then
    ssh "$TARGET" "/root/emaldo-local/install.sh"
fi

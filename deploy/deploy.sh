#!/bin/sh
# Deploy to the server from macOS.
#   ./deploy/deploy.sh           build the server, install it and the command
#                                wrappers, and restart the service
#   ./deploy/deploy.sh clients   build the client binaries and upload them
set -eu
cd "$(dirname "$0")/.."
host=root@sts2.dento.fi

if [ "${1:-server}" = clients ]; then
    ./build-clients.sh
    for f in builds/modman-client-*; do
        # Upload under another name first, so a client never downloads half a file.
        scp -q "$f" "$host:/var/lib/modman/builds/.part"
        ssh "$host" "chmod 644 /var/lib/modman/builds/.part && mv /var/lib/modman/builds/.part /var/lib/modman/builds/$(basename "$f")"
    done
    exit
fi

target=x86_64-unknown-linux-musl
CC_x86_64_unknown_linux_musl=x86_64-linux-musl-gcc \
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=x86_64-linux-musl-gcc \
    cargo build --release -p modman-server --target "$target"
scp -q "target/$target/release/modman-server" "$host:/opt/modman/bin/modman-server.new"
scp -qp deploy/modman-invite deploy/modman-admin deploy/modman-unadmin "$host:/usr/local/bin/"
ssh "$host" 'chmod 755 /opt/modman/bin/modman-server.new &&
    mv /opt/modman/bin/modman-server.new /opt/modman/bin/modman-server &&
    systemctl restart modman && sleep 1 && systemctl is-active modman'

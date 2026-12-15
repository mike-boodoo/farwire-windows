#!/usr/bin/env bash
# Sets up a farwire relay on a Debian or Ubuntu server, so DAWs on any computer can meet.
#
#   sudo bash setup-relay.sh                                  plain relay on port 7447
#   sudo bash setup-relay.sh --domain relay.example.com --email you@example.com
#                                                             also TLS on port 443, with a
#                                                             Let's Encrypt certificate
#
# Point the domain's DNS (an A record) at this server before using --domain.
# Run it again to update farwire; sessions are kept in /var/lib/farwire.
# Options: --repo URL, --ref BRANCH_OR_TAG (default: main), --max-per-ip N (default 64).
set -euo pipefail

DOMAIN=""
EMAIL=""
REPO="https://github.com/mike-boodoo/farwire-windows.git"
REF="main"
MAX_PER_IP=64
while [ $# -gt 0 ]; do
  case "$1" in
    --domain) DOMAIN="$2"; shift 2 ;;
    --email) EMAIL="$2"; shift 2 ;;
    --repo) REPO="$2"; shift 2 ;;
    --ref) REF="$2"; shift 2 ;;
    --max-per-ip) MAX_PER_IP="$2"; shift 2 ;;
    -h|--help) sed -n '2,14p' "$0"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

if [ "$(id -u)" -ne 0 ]; then
  echo "Run this as root: sudo bash $0 $*" >&2
  exit 1
fi
if [ -n "$DOMAIN" ] && [ -z "$EMAIL" ]; then
  echo "--domain needs --email too (Let's Encrypt sends certificate expiry notices there)" >&2
  exit 2
fi

step() { printf '\n==> %s\n' "$*"; }

step "Installing build tools"
export DEBIAN_FRONTEND=noninteractive
apt-get update -q
apt-get install -y -q build-essential pkg-config git curl ca-certificates
if [ -n "$DOMAIN" ]; then
  apt-get install -y -q certbot
fi

# Building needs about 2 GB of memory; small servers get a swap file for it.
MEM_KB=$(awk '/MemTotal/ {print $2}' /proc/meminfo)
if [ "$MEM_KB" -lt 1900000 ] && ! swapon --show | grep -q .; then
  step "Adding a 2 GB swap file (this server has $((MEM_KB / 1024)) MB of memory)"
  fallocate -l 2G /swapfile || dd if=/dev/zero of=/swapfile bs=1M count=2048
  chmod 600 /swapfile
  mkswap /swapfile
  swapon /swapfile
  grep -q '^/swapfile ' /etc/fstab || echo '/swapfile none swap sw 0 0' >> /etc/fstab
fi

step "Installing Rust"
export RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo
if [ ! -x /opt/cargo/bin/cargo ]; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable --no-modify-path
fi
export PATH="/opt/cargo/bin:$PATH"
rustup update stable >/dev/null

step "Building the relay from $REPO ($REF)"
SRC=/opt/farwire-src
if [ -d "$SRC/.git" ]; then
  git -C "$SRC" fetch --depth 1 origin "$REF"
  git -C "$SRC" checkout -q --force FETCH_HEAD
else
  rm -rf "$SRC"
  git clone --depth 1 --branch "$REF" "$REPO" "$SRC"
fi
(cd "$SRC" && cargo build --release --locked -p farwire --bin relay)
install -m 755 "$SRC/target/release/relay" /usr/local/bin/farwire-relay

step "Creating the farwire user and data directory"
id farwire >/dev/null 2>&1 || useradd --system --home /var/lib/farwire --shell /usr/sbin/nologin farwire
install -d -o farwire -g farwire -m 700 /var/lib/farwire
install -d -o root -g farwire -m 750 /etc/farwire

ARGS="0.0.0.0:7447 --data /var/lib/farwire --max-per-ip $MAX_PER_IP"
if [ -n "$DOMAIN" ]; then
  step "Getting a certificate for $DOMAIN from Let's Encrypt"
  # The relay reads its own copy of the certificate; this hook refreshes that copy on
  # every renewal, and the relay picks it up within a minute without restarting.
  mkdir -p /etc/letsencrypt/renewal-hooks/deploy
  cat > /etc/letsencrypt/renewal-hooks/deploy/farwire-relay <<HOOK
#!/bin/sh
set -e
install -o root -g farwire -m 640 /etc/letsencrypt/live/$DOMAIN/fullchain.pem /etc/farwire/fullchain.pem
install -o root -g farwire -m 640 /etc/letsencrypt/live/$DOMAIN/privkey.pem /etc/farwire/privkey.pem
HOOK
  chmod 755 /etc/letsencrypt/renewal-hooks/deploy/farwire-relay
  if command -v ufw >/dev/null && ufw status | grep -q active; then ufw allow 80/tcp; fi
  certbot certonly --standalone --non-interactive --agree-tos -m "$EMAIL" -d "$DOMAIN" --keep-until-expiring
  /etc/letsencrypt/renewal-hooks/deploy/farwire-relay
  ARGS="$ARGS --tls 0.0.0.0:443 --cert /etc/farwire/fullchain.pem --key /etc/farwire/privkey.pem"
fi

step "Starting the relay as a service"
cat > /etc/systemd/system/farwire-relay.service <<UNIT
[Unit]
Description=farwire relay
After=network-online.target
Wants=network-online.target

[Service]
User=farwire
Group=farwire
ExecStart=/usr/local/bin/farwire-relay $ARGS
Restart=always
RestartSec=2
# Port 443 without running as root.
AmbientCapabilities=CAP_NET_BIND_SERVICE
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ReadWritePaths=/var/lib/farwire
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable farwire-relay >/dev/null
systemctl restart farwire-relay

if command -v ufw >/dev/null && ufw status | grep -q active; then
  ufw allow 7447/tcp
  [ -n "$DOMAIN" ] && ufw allow 443/tcp
fi

sleep 2
step "Checking it answers"
if [ -n "$DOMAIN" ]; then
  ADDR="tls://$DOMAIN"
else
  ADDR="$(hostname -I | awk '{print $1}'):7447"
fi
if farwire-relay --check "$ADDR"; then
  cat <<DONE

Your farwire relay is running. In the farwire window, under Development environment,
set the public relay to:

    $ADDR

then choose "Anyone (internet)". Every farwire on that computer uses it from then on.

  status:   systemctl status farwire-relay
  logs:     journalctl -u farwire-relay -f
  update:   run this script again
DONE
else
  echo "The relay didn't answer at $ADDR. See: journalctl -u farwire-relay" >&2
  exit 1
fi

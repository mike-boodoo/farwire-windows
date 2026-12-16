# Running a public farwire relay

DAWs on different computers meet at a relay they can all reach. This folder sets one
up on a server of your own.

## What you need

- A small Linux server with a public IP address: a VPS from Hetzner, DigitalOcean,
  Vultr or similar. 1 vCPU and 1 GB of memory is enough; Debian 12 or Ubuntu 22.04 or later.
- Optional but recommended: a domain name (or subdomain, like `relay.example.com`) with an
  A record pointing at the server. It gives you TLS on port 443, which gets through
  networks that only let web traffic out.
- Ports open in the provider's firewall (often a "security group" or "firewall" page in
  their control panel): TCP 7447, and with a domain TCP 80 (for the certificate) and 443.
  The script opens them in `ufw` if it's on.

## Set it up

Log in to the server (`ssh root@your-server`) and run:

    curl -fsSLO https://raw.githubusercontent.com/mike-boodoo/farwire-windows/main/deploy/setup-relay.sh
    sudo bash setup-relay.sh --domain relay.example.com --email you@example.com

or, without a domain, a plain relay on port 7447:

    sudo bash setup-relay.sh

The script:

1. installs build tools and Rust (in `/opt`), and adds a swap file on servers with less
   than 2 GB of memory so the build fits;
2. builds `relay` from this repository and installs it as `/usr/local/bin/farwire-relay`;
3. with `--domain`, gets a Let's Encrypt certificate and installs a renewal hook that
   copies it where the relay reads it (the relay notices renewed files within a minute);
4. runs the relay as the `farwire-relay` systemd service, as its own `farwire` user,
   keeping sessions in `/var/lib/farwire`;
5. checks that it answers, and prints the address to use.

Run it again to update to the latest farwire. `--ref` builds another branch or tag.

## Use it

In the farwire plugin window, under **Development environment**, put the address in
**Public relay** (`tls://relay.example.com`, or `203.0.113.7:7447` without a domain),
press **Save**, and set **Who can join** to **Anyone (internet)**. The dev session moves
there with its history, and its invite link and code work from anywhere. New sessions
started with no relay set use it too.

Check it from anywhere with `farwire-relay --check tls://relay.example.com`.

## Look after it

    systemctl status farwire-relay
    journalctl -u farwire-relay -f
    systemctl restart farwire-relay

The relay keeps every session's history (encrypted, it can't read it) in
`/var/lib/farwire`, so it grows with finished takes. `--max-per-ip` (64 by default)
limits connections from one address.

## Render (how farwire's own relay runs)

`render.yaml` at the repository root describes the relay as a free Docker web service:
in Render, **New > Blueprint**, pick the repository, and it builds
`deploy/render.Dockerfile`. The relay takes WebSocket connections on `$PORT` behind Render's
HTTPS, so DAWs use `wss://<service>.onrender.com`. farwire's own is
`wss://farwire-relay.onrender.com`, built into the plugin as the default public relay.

The free plan sleeps after 15 minutes without traffic (the plugin waits up to 90 seconds
for it to wake) and has no lasting disk, so sessions it kept are forgotten when it restarts.
For lasting sessions, use a paid plan and add a disk mounted at `/data`.

## The cloud studio on Render

`render.yaml` also describes **farwire-studio**, the web service the Nanofax website's
Studio page sends recorded vocals to for auto-tune (`deploy/studio.Dockerfile`). Syncing
the Blueprint in Render creates it at `https://farwire-studio.onrender.com`. It keeps
nothing, so it needs no disk. `FARWIRE_STUDIO_ORIGINS` (comma separated) lists the web
origins allowed to call it; add your own domain there if the site moves. Check it with
`curl https://farwire-studio.onrender.com/healthz`.

## Docker

    docker build -f deploy/Dockerfile -t farwire-relay .
    docker run -d --name farwire-relay --restart unless-stopped -p 7447:7447 -v farwire:/data farwire-relay

The Dockerfile's comments show how to add TLS with a certificate you mount.

## A relay without a domain, with TLS

`farwire-relay 0.0.0.0:7447 --data DIR --tls 0.0.0.0:443 --self-signed 203.0.113.7` makes
a certificate for that address and keeps it as `DIR/relay-cert.pem`. Each DAW trusts it
when `FARWIRE_RELAY_CA` points at a copy of that file. A domain with Let's Encrypt is
simpler: nothing to copy.

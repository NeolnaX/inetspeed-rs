# inetspeed-rs

Lightweight, pure-Rust multi-connection & multi-WAN speedtest CLI (Apple CDN / Cloudflare / OpenWrt), built for the [CampusWRT](https://github.com/NeolnaX/CampusWRT-CI) ecosystem.

Inspired by Apple `networkQuality` and [nxtrace/iNetSpeed-CLI](https://github.com/nxtrace/iNetSpeed-CLI), redesigned from scratch in Rust to solve multi-WAN aggregation accuracy, Bufferbloat measurement, and embedded router binary size.

## Why Rust & What's Different

- **True per-thread independent TCP connections (HTTP/1.1 ALPN)**: Every worker thread opens its own independent TCP+TLS socket instead of multiplexing all threads onto a single HTTP/2 connection. On multi-WAN routers ([CampusMWAN](https://github.com/NeolnaX/campus-mwan), `mwan3`, ECMP, ROS PCC), a single `inetspeed --threads 8` command immediately saturates all WAN links instead of capping at a single line.
- **Isolated loaded-latency prober & Bufferbloat grade (`A+`–`F`)**: Loaded latency runs over a dedicated keep-alive TLS socket completely separate from data workers, avoiding HTTP/2 head-of-line blocking inflation and measuring real router queuing delay.
- **Native multi-WAN per-interface benchmarking (`--ifaces`)**: Uses Linux `SO_BINDTODEVICE` (`--iface` / `--ifaces wan1,wan2,...`) or `--bind <ip>` to benchmark multiple WAN interfaces concurrently and output per-WAN + aggregate throughput in human-readable or `--json` format.
- **Ultra-lean static binary for OpenWrt**: Built with `std::thread` + `rustls` (`ring` + embedded `webpki-roots`) and zero async runtime — no system OpenSSL or `ca-bundle` required, ~1.5 MB stripped static binary (~550 KB in SquashFS), < 4 MB RAM, zero GC jitter.
- **Multi-DoH endpoint discovery**: Queries AliDNS (`223.5.5.5`), DNSPod (`1.12.12.12`), Cloudflare (`1.1.1.1`) and system DNS in parallel, probes candidate nodes concurrently, and supports interactive selection or `-y` auto-select.

## Quick Start

```bash
# Default interactive test (Apple CDN, 4 independent TCP threads)
inetspeed

# Non-interactive IPv4 multi-WAN aggregation test (8 independent TCP connections)
inetspeed -4 -y --threads 8 --timeout 10

# Download-only, skip single-thread round, JSON output
inetspeed -4 -y -d -s --threads 16 --json --no-metadata

# Cloudflare preset
inetspeed --preset cloudflare -y --threads 8

# Parallel per-WAN breakdown on a Linux / OpenWrt router (requires root / CAP_NET_RAW)
sudo inetspeed -4 -y --ifaces wan1,wan2,wan3,wan4 --threads 2 --timeout 8
```

## Build

```bash
# Run unit tests
cargo test

# Native release binary (stripped, LTO, opt-level="z")
cargo build --release

# Static Linux x86_64 / OpenWrt ARM64 builds
cargo build --release --target x86_64-unknown-linux-musl
cargo build --release --target aarch64-unknown-linux-musl
```

## OpenWrt Packaging

An OpenWrt package Makefile is provided in `openwrt/inetspeed-rs/Makefile`.

## License

MIT License — Copyright (c) 2026 NeolnaX.

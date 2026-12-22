use std::net::IpAddr;
use std::sync::Arc;
use std::thread;

use rustls::ClientConfig;
use serde::Serialize;

use crate::config::Config;
use crate::latency::measure_idle_latency;
use crate::net::{BindOptions, ParsedUrl};
use crate::stats::{round2, LatencySummary};
use crate::transfer::{run_round, Direction, RoundSpec};

#[derive(Clone, Debug, Serialize)]
pub struct WanBenchResult {
    pub iface: String,
    pub status: String,
    pub idle_latency: LatencySummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dl_mbps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ul_mbps: Option<f64>,
    pub dl_bytes: u64,
    pub ul_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MultiWanReport {
    pub endpoint_ip: IpAddr,
    pub threads_per_wan: usize,
    pub timeout_seconds: u64,
    pub total_dl_mbps: f64,
    pub total_ul_mbps: f64,
    pub wans: Vec<WanBenchResult>,
}

/// Runs parallel per-WAN speedtests bound via `SO_BINDTODEVICE` across `cfg.ifaces`.
pub fn run_multi_wan(
    cfg: &Config,
    target_ip: IpAddr,
    dl_url: &ParsedUrl,
    ul_url: &ParsedUrl,
    lat_url: &ParsedUrl,
    tls_cfg: &Arc<ClientConfig>,
) -> MultiWanReport {
    let threads_per_wan = cfg.threads.max(1);
    let mut handles = Vec::with_capacity(cfg.ifaces.len());

    for (idx, iface) in cfg.ifaces.iter().enumerate() {
        let iface_name = iface.clone();
        let cfg_cl = cfg.clone();
        let dl_u = dl_url.clone();
        let ul_u = ul_url.clone();
        let lat_u = lat_url.clone();
        let tls = Arc::clone(tls_cfg);

        handles.push(thread::spawn(move || {
            // Tiny stagger prevents simultaneous TLS handshake bursts from triggering CDN rate-limits
            if idx > 0 {
                thread::sleep(std::time::Duration::from_millis((idx as u64) * 60));
            }
            let bind = BindOptions {
                iface: Some(iface_name.clone()),
                bind_ip: cfg_cl.bind_ip,
            };

            let idle_cnt = cfg_cl.latency_count.min(8).max(3);
            let idle = measure_idle_latency(target_ip, &lat_u, idle_cnt, &tls, &bind);
            if idle.status != "ok" {
                return WanBenchResult {
                    iface: iface_name,
                    status: "error".to_string(),
                    idle_latency: idle,
                    dl_mbps: None,
                    ul_mbps: None,
                    dl_bytes: 0,
                    ul_bytes: 0,
                    error: Some("interface unreachable or SO_BINDTODEVICE failed".to_string()),
                };
            }

            let mut dl_mbps = None;
            let mut dl_bytes = 0u64;
            let mut any_ok = false;
            if !cfg_cl.upload_only {
                let spec = RoundSpec {
                    name: format!("dl:{iface_name}"),
                    direction: Direction::Download,
                    threads: threads_per_wan,
                    url: &dl_u,
                    raw_url: &cfg_cl.dl_url,
                    latency_url: &lat_u,
                    target_ip,
                    upload_method: cfg_cl.upload_method,
                    timeout_seconds: cfg_cl.timeout_seconds,
                    max_bytes_per_thread: cfg_cl.max_bytes,
                    tls_cfg: &tls,
                    bind: &bind,
                    measure_loaded_latency: false,
                };
                let r = run_round(&spec, |_, _, _| {});
                dl_mbps = Some(r.mbps);
                dl_bytes = r.total_bytes;
                if r.status == "ok" || r.total_bytes > 0 {
                    any_ok = true;
                }
            }

            let mut ul_mbps = None;
            let mut ul_bytes = 0u64;
            if !cfg_cl.download_only {
                let spec = RoundSpec {
                    name: format!("ul:{iface_name}"),
                    direction: Direction::Upload,
                    threads: threads_per_wan,
                    url: &ul_u,
                    raw_url: &cfg_cl.ul_url,
                    latency_url: &lat_u,
                    target_ip,
                    upload_method: cfg_cl.upload_method,
                    timeout_seconds: cfg_cl.timeout_seconds,
                    max_bytes_per_thread: cfg_cl.max_bytes,
                    tls_cfg: &tls,
                    bind: &bind,
                    measure_loaded_latency: false,
                };
                let r = run_round(&spec, |_, _, _| {});
                ul_mbps = Some(r.mbps);
                ul_bytes = r.total_bytes;
                if r.status == "ok" || r.total_bytes > 0 {
                    any_ok = true;
                }
            }

            WanBenchResult {
                iface: iface_name,
                status: if any_ok { "ok" } else { "error" }.to_string(),
                idle_latency: idle,
                dl_mbps,
                ul_mbps,
                dl_bytes,
                ul_bytes,
                error: if any_ok {
                    None
                } else {
                    Some("transfer failed".to_string())
                },
            }
        }));
    }

    let mut wans = Vec::with_capacity(cfg.ifaces.len());
    for h in handles {
        if let Ok(r) = h.join() {
            wans.push(r);
        }
    }

    let total_dl: f64 = wans.iter().filter_map(|w| w.dl_mbps).sum();
    let total_ul: f64 = wans.iter().filter_map(|w| w.ul_mbps).sum();

    MultiWanReport {
        endpoint_ip: target_ip,
        threads_per_wan,
        timeout_seconds: cfg.timeout_seconds,
        total_dl_mbps: round2(total_dl),
        total_ul_mbps: round2(total_ul),
        wans,
    }
}

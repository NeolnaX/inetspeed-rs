use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, ToSocketAddrs};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rustls::ClientConfig;
use serde::{Deserialize, Serialize};

use crate::config::IpFamily;
use crate::net::{http_get_once, BindOptions, HttpStream, ParsedUrl};
use crate::stats::round2;

#[derive(Clone, Debug, Serialize)]
pub struct CandidateEndpoint {
    pub ip: IpAddr,
    pub rtt_ms: Option<f64>,
    pub source: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Deserialize)]
struct DohResponse {
    #[serde(rename = "Answer")]
    answer: Option<Vec<DohAnswer>>,
}

#[derive(Deserialize)]
struct DohAnswer {
    #[serde(rename = "type")]
    rtype: u16,
    data: String,
}

fn matches_family(ip: IpAddr, family: IpFamily) -> bool {
    match family {
        IpFamily::Any => true,
        IpFamily::V4 => ip.is_ipv4(),
        IpFamily::V6 => ip.is_ipv6(),
    }
}

/// Discovers candidate IPs for `latency_url.host` via system DNS + parallel DoH JSON resolvers,
/// then probes TCP+TLS+HTTP RTT to each candidate concurrently and returns them sorted by RTT.
pub fn discover_endpoints(
    latency_url: &ParsedUrl,
    family: IpFamily,
    tls_cfg: &Arc<ClientConfig>,
    bind: &BindOptions,
) -> Vec<CandidateEndpoint> {
    // If host is already an IP literal, probe it directly.
    if let Ok(ip) = latency_url.host.parse::<IpAddr>() {
        return vec![probe_single(ip, "literal", latency_url, tls_cfg, bind)];
    }

    let mut found: BTreeMap<IpAddr, String> = BTreeMap::new();

    // 1. System DNS (fast local resolver)
    if let Ok(addrs) = (latency_url.host.as_str(), latency_url.port).to_socket_addrs() {
        for sa in addrs {
            let ip = sa.ip();
            if matches_family(ip, family) {
                found.entry(ip).or_insert_with(|| "dns".to_string());
            }
        }
    }

    // 2. Parallel DoH JSON queries (AliDNS, DNSPod, Cloudflare) to discover multi-edge CDN IPs
    let mut doh_specs: Vec<(IpAddr, &str, &str, &str)> = Vec::new();
    let types: &[&str] = match family {
        IpFamily::V4 => &["A"],
        IpFamily::V6 => &["AAAA"],
        IpFamily::Any => &["A", "AAAA"],
    };
    let resolvers: &[(IpAddr, &str, &str)] = &[
        (IpAddr::from([223, 5, 5, 5]), "223.5.5.5", "/resolve"),
        (IpAddr::from([1, 12, 12, 12]), "doh.pub", "/resolve"),
        (
            IpAddr::from([1, 1, 1, 1]),
            "cloudflare-dns.com",
            "/dns-query",
        ),
    ];
    for &(rip, host, path) in resolvers {
        for &qtype in types {
            doh_specs.push((rip, host, path, qtype));
        }
    }

    let host_owned = latency_url.host.clone();
    let handles: Vec<_> = doh_specs
        .into_iter()
        .map(|(rip, sni, path, qtype)| {
            let qhost = host_owned.clone();
            let tls = Arc::clone(tls_cfg);
            let b = bind.clone();
            thread::spawn(move || query_doh(rip, sni, path, &qhost, qtype, &tls, &b))
        })
        .collect();

    for h in handles {
        if let Ok(ips) = h.join() {
            for ip in ips {
                if matches_family(ip, family) {
                    found.entry(ip).or_insert_with(|| "doh".to_string());
                }
            }
        }
    }

    if found.is_empty() {
        return Vec::new();
    }

    // Limit concurrent probes to at most 16 unique IPs (prefer IPv4 diversity + IPv6)
    let mut candidates_raw: Vec<(IpAddr, String)> = found.into_iter().collect();
    candidates_raw.truncate(16);

    let probe_handles: Vec<_> = candidates_raw
        .into_iter()
        .map(|(ip, src)| {
            let url = latency_url.clone();
            let tls = Arc::clone(tls_cfg);
            let b = bind.clone();
            thread::spawn(move || probe_single(ip, &src, &url, &tls, &b))
        })
        .collect();

    let mut probed: Vec<CandidateEndpoint> = probe_handles
        .into_iter()
        .filter_map(|h| h.join().ok())
        .collect();

    probed.sort_by(|a, b| match (a.rtt_ms, b.rtt_ms) {
        (Some(ra), Some(rb)) => ra.total_cmp(&rb),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.ip.cmp(&b.ip),
    });

    probed
}

fn query_doh(
    resolver_ip: IpAddr,
    sni_host: &str,
    path: &str,
    query_name: &str,
    qtype: &str,
    tls_cfg: &Arc<ClientConfig>,
    bind: &BindOptions,
) -> Vec<IpAddr> {
    let url = ParsedUrl {
        https: true,
        host: sni_host.to_string(),
        port: 443,
        path_and_query: format!("{path}?name={query_name}&type={qtype}"),
    };
    let Ok((status, body, _)) = http_get_once(
        resolver_ip,
        &url,
        "Accept: application/dns-json\r\n",
        tls_cfg,
        bind,
        Duration::from_secs(3),
        32_768,
    ) else {
        return Vec::new();
    };
    if status != 200 {
        return Vec::new();
    }
    let Ok(resp) = serde_json::from_slice::<DohResponse>(&body) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for ans in resp.answer.unwrap_or_default() {
        if ans.rtype == 1 || ans.rtype == 28 {
            if let Ok(ip) = ans.data.trim().parse::<IpAddr>() {
                if seen.insert(ip) {
                    out.push(ip);
                }
            }
        }
    }
    out
}

/// Probes a single endpoint IP (TCP + TLS handshake + 1 HTTP GET on `/small`).
pub fn probe_single(
    ip: IpAddr,
    source: &str,
    latency_url: &ParsedUrl,
    tls_cfg: &Arc<ClientConfig>,
    bind: &BindOptions,
) -> CandidateEndpoint {
    let timeout = Duration::from_secs(4);
    let t0 = Instant::now();
    match HttpStream::connect(
        ip,
        latency_url.port,
        &latency_url.host,
        latency_url.https,
        tls_cfg,
        bind,
        timeout,
        timeout,
    ) {
        Ok(mut stream) => {
            // Measure warm HTTP request RTT after TLS handshake so RTT reflects real path latency
            let _ = &t0;
            let req = format!(
                "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {}\r\nConnection: close\r\n\r\n",
                latency_url.path_and_query,
                latency_url.host_header(),
                crate::net::user_agent()
            );
            let req_start = Instant::now();
            use std::io::Write;
            if let Err(e) = stream.write_all(req.as_bytes()) {
                return CandidateEndpoint {
                    ip,
                    rtt_ms: None,
                    source: source.to_string(),
                    status: "error".to_string(),
                    error: Some(e.to_string()),
                };
            }
            match crate::net::read_response_head(&mut stream) {
                Ok(head) if (200..400).contains(&head.status) => {
                    let _ = crate::net::read_small_body(&mut stream, &head, 4096);
                    let rtt = req_start.elapsed().as_secs_f64() * 1000.0;
                    CandidateEndpoint {
                        ip,
                        rtt_ms: Some(round2(rtt)),
                        source: source.to_string(),
                        status: "ok".to_string(),
                        error: None,
                    }
                }
                Ok(head) => CandidateEndpoint {
                    ip,
                    rtt_ms: None,
                    source: source.to_string(),
                    status: "error".to_string(),
                    error: Some(format!("HTTP {}", head.status)),
                },
                Err(e) => CandidateEndpoint {
                    ip,
                    rtt_ms: None,
                    source: source.to_string(),
                    status: "error".to_string(),
                    error: Some(e.to_string()),
                },
            }
        }
        Err(e) => CandidateEndpoint {
            ip,
            rtt_ms: None,
            source: source.to_string(),
            status: "error".to_string(),
            error: Some(e),
        },
    }
}

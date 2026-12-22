use std::io::Write;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustls::ClientConfig;

use crate::net::{read_response_head, read_small_body, user_agent, BindOptions, HttpStream, ParsedUrl};
use crate::stats::LatencySummary;

/// Persistent keep-alive HTTP/1.1 latency prober on its own isolated TCP+TLS socket.
/// Keeping this socket separate from data workers avoids HTTP/2 head-of-line blocking
/// and measures true router/network Bufferbloat under load.
struct KeepAliveProber {
    target_ip: IpAddr,
    url: ParsedUrl,
    tls_cfg: Arc<ClientConfig>,
    bind: BindOptions,
    timeout: Duration,
    req_bytes: Vec<u8>,
    stream: Option<HttpStream>,
}

impl KeepAliveProber {
    fn new(
        target_ip: IpAddr,
        url: ParsedUrl,
        tls_cfg: Arc<ClientConfig>,
        bind: BindOptions,
        timeout: Duration,
    ) -> Self {
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {}\r\nConnection: keep-alive\r\n\r\n",
            url.path_and_query,
            url.host_header(),
            user_agent()
        );
        Self {
            target_ip,
            url,
            tls_cfg,
            bind,
            timeout,
            req_bytes: req.into_bytes(),
            stream: None,
        }
    }

    fn ensure_connected(&mut self) -> Result<(), String> {
        if self.stream.is_none() {
            let s = HttpStream::connect(
                self.target_ip,
                self.url.port,
                &self.url.host,
                self.url.https,
                &self.tls_cfg,
                &self.bind,
                self.timeout,
                self.timeout,
            )?;
            self.stream = Some(s);
        }
        Ok(())
    }

    fn probe_once(&mut self) -> Result<f64, String> {
        // Attempt once on existing keep-alive socket; if stale, reconnect once transparently.
        for attempt in 0..2 {
            self.ensure_connected()?;
            let s = self.stream.as_mut().unwrap();
            let t0 = Instant::now();
            let res = (|| -> Result<bool, String> {
                s.write_all(&self.req_bytes)
                    .map_err(|e| format!("write: {e}"))?;
                let head = read_response_head(s).map_err(|e| format!("head: {e}"))?;
                if !(200..400).contains(&head.status) {
                    return Err(format!("HTTP {}", head.status));
                }
                read_small_body(s, &head, 4096).map_err(|e| format!("body: {e}"))?;
                Ok(head.close_after)
            })();

            match res {
                Ok(close_after) => {
                    let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    if close_after {
                        self.stream = None;
                    }
                    return Ok(rtt_ms);
                }
                Err(e) => {
                    self.stream = None;
                    if attempt == 1 {
                        return Err(e);
                    }
                }
            }
        }
        Err("probe failed".to_string())
    }
}

/// Samples idle RTT `count` times over a warmed keep-alive connection.
pub fn measure_idle_latency(
    target_ip: IpAddr,
    url: &ParsedUrl,
    count: usize,
    tls_cfg: &Arc<ClientConfig>,
    bind: &BindOptions,
) -> LatencySummary {
    let mut prober = KeepAliveProber::new(
        target_ip,
        url.clone(),
        Arc::clone(tls_cfg),
        bind.clone(),
        Duration::from_secs(3),
    );
    // Warm up connection (discard TCP+TLS handshake cost from RTT stats)
    let _ = prober.ensure_connected();

    let mut samples = Vec::with_capacity(count);
    let mut failures = 0usize;

    for i in 0..count {
        match prober.probe_once() {
            Ok(ms) => samples.push(ms),
            Err(_) => failures += 1,
        }
        if i + 1 < count {
            thread::sleep(Duration::from_millis(60));
        }
    }

    LatencySummary::from_samples(&samples, failures)
}

pub struct LoadedLatencyGuard {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<LatencySummary>,
}

impl LoadedLatencyGuard {
    /// Starts an isolated background loaded-latency prober that samples every ~120ms until stopped.
    pub fn start(
        target_ip: IpAddr,
        url: &ParsedUrl,
        tls_cfg: &Arc<ClientConfig>,
        bind: &BindOptions,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let url_owned = url.clone();
        let tls = Arc::clone(tls_cfg);
        let b = bind.clone();

        let handle = thread::spawn(move || {
            let mut prober = KeepAliveProber::new(
                target_ip,
                url_owned,
                tls,
                b,
                Duration::from_millis(2000),
            );
            let _ = prober.ensure_connected();
            let mut samples = Vec::with_capacity(128);
            let mut failures = 0usize;

            // Brief delay so workers ramp up before sampling loaded RTT
            thread::sleep(Duration::from_millis(300));
            while !stop_bg.load(Ordering::Relaxed) {
                match prober.probe_once() {
                    Ok(ms) => {
                        if !stop_bg.load(Ordering::Relaxed) {
                            samples.push(ms);
                        }
                    }
                    Err(_) => {
                        if !stop_bg.load(Ordering::Relaxed) {
                            failures += 1;
                        }
                    }
                }
                // Sleep in small increments so stop() completes cleanly within 40ms
                for _ in 0..3 {
                    if stop_bg.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(40));
                }
            }
            LatencySummary::from_samples(&samples, failures)
        });

        Self { stop, handle }
    }

    pub fn stop(self) -> LatencySummary {
        self.stop.store(true, Ordering::Relaxed);
        self.handle
            .join()
            .unwrap_or_else(|_| LatencySummary::from_samples(&[], 0))
    }
}

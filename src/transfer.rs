use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rustls::ClientConfig;
use serde::Serialize;

use crate::config::UploadMethod;
use crate::latency::LoadedLatencyGuard;
use crate::net::{read_response_head, user_agent, BindOptions, HttpStream, ParsedUrl};
use crate::stats::{bytes_to_mbps, round2, LatencySummary};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Download,
    Upload,
}

#[derive(Clone, Debug, Serialize)]
pub struct RoundResult {
    pub name: String,
    pub direction: Direction,
    pub threads: usize,
    pub independent_tcp_sockets: usize,
    pub status: String,
    pub url: String,
    pub total_bytes: u64,
    pub duration_ms: u64,
    pub mbps: f64,
    pub peak_mbps: f64,
    pub fault_count: usize,
    pub loaded_latency: LatencySummary,
}

pub struct RoundSpec<'a> {
    pub name: String,
    pub direction: Direction,
    pub threads: usize,
    pub url: &'a ParsedUrl,
    pub raw_url: &'a str,
    pub latency_url: &'a ParsedUrl,
    pub target_ip: IpAddr,
    pub upload_method: UploadMethod,
    pub timeout_seconds: u64,
    pub max_bytes_per_thread: u64,
    pub tls_cfg: &'a Arc<ClientConfig>,
    pub bind: &'a BindOptions,
    pub measure_loaded_latency: bool,
}

/// Runs one transfer round (Download or Upload) with `spec.threads` workers.
/// Every worker establishes its OWN independent TCP+TLS HTTP/1.1 connection so
/// multi-WAN routers (CampusMWAN / mwan3 / ECMP) distribute all threads across WANs.
pub fn run_round<F>(spec: &RoundSpec<'_>, mut on_progress: F) -> RoundResult
where
    F: FnMut(f64, f64, f64), // (elapsed_s, instant_mbps, avg_mbps)
{
    let total_bytes = Arc::new(AtomicU64::new(0));
    let connected_sockets = Arc::new(AtomicUsize::new(0));
    let faults = Arc::new(AtomicUsize::new(0));
    let stop_flag = Arc::new(AtomicBool::new(false));

    let duration = Duration::from_secs(spec.timeout_seconds);
    let started = Instant::now();
    let deadline = started + duration;

    let loaded_guard = if spec.measure_loaded_latency {
        Some(LoadedLatencyGuard::start(
            spec.target_ip,
            spec.latency_url,
            spec.tls_cfg,
            spec.bind,
        ))
    } else {
        None
    };

    let mut handles = Vec::with_capacity(spec.threads);
    for worker_id in 0..spec.threads {
        let url = spec.url.clone();
        let target_ip = spec.target_ip;
        let tls = Arc::clone(spec.tls_cfg);
        let bind = spec.bind.clone();
        let bytes_counter = Arc::clone(&total_bytes);
        let conn_counter = Arc::clone(&connected_sockets);
        let fault_counter = Arc::clone(&faults);
        let stop = Arc::clone(&stop_flag);
        let dir = spec.direction;
        let max_bytes = spec.max_bytes_per_thread;
        let ul_method = spec.upload_method;

        handles.push(thread::spawn(move || {
            let ok = match dir {
                Direction::Download => download_worker(
                    target_ip,
                    &url,
                    &tls,
                    &bind,
                    deadline,
                    max_bytes,
                    &bytes_counter,
                    &conn_counter,
                    &stop,
                ),
                Direction::Upload => upload_worker(
                    worker_id,
                    target_ip,
                    &url,
                    ul_method,
                    &tls,
                    &bind,
                    deadline,
                    max_bytes,
                    &bytes_counter,
                    &conn_counter,
                    &stop,
                ),
            };
            if !ok {
                fault_counter.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    // Monitor progress every 200ms until deadline or all workers exit early (max_bytes reached)
    let mut prev_bytes = 0u64;
    let mut prev_ts = started;
    let mut peak_mbps = 0.0f64;

    loop {
        thread::sleep(Duration::from_millis(200));
        let now = Instant::now();
        let cur_bytes = total_bytes.load(Ordering::Relaxed);
        let dt = now.duration_since(prev_ts).as_secs_f64();
        let elapsed = now.duration_since(started).as_secs_f64();

        let inst_mbps = bytes_to_mbps(cur_bytes.saturating_sub(prev_bytes), dt);
        let avg_mbps = bytes_to_mbps(cur_bytes, elapsed);
        // Skip first 1.0s warmup so initial TCP SO_SNDBUF fill does not skew upload peak
        if elapsed >= 1.0 && inst_mbps > peak_mbps {
            peak_mbps = inst_mbps;
        }
        on_progress(elapsed.min(spec.timeout_seconds as f64), inst_mbps, avg_mbps);

        prev_bytes = cur_bytes;
        prev_ts = now;

        let all_done = handles.iter().all(|h| h.is_finished());
        if now >= deadline || all_done {
            stop_flag.store(true, Ordering::Relaxed);
            break;
        }
    }

    for h in handles {
        let _ = h.join();
    }

    let elapsed_ms = started.elapsed().as_millis().max(1) as u64;
    let loaded_latency = match loaded_guard {
        Some(g) => g.stop(),
        None => LatencySummary::from_samples(&[], 0),
    };

    let final_bytes = total_bytes.load(Ordering::Relaxed);
    let eff_secs = (elapsed_ms as f64 / 1000.0).min(spec.timeout_seconds as f64 + 0.5);
    let mbps = bytes_to_mbps(final_bytes, eff_secs);
    let fault_count = faults.load(Ordering::Relaxed);
    let status = if final_bytes == 0 {
        "failed"
    } else if fault_count > 0 {
        "degraded"
    } else {
        "ok"
    };

    RoundResult {
        name: spec.name.clone(),
        direction: spec.direction,
        threads: spec.threads,
        independent_tcp_sockets: connected_sockets.load(Ordering::Relaxed),
        status: status.to_string(),
        url: spec.raw_url.to_string(),
        total_bytes: final_bytes,
        duration_ms: elapsed_ms,
        mbps: round2(mbps),
        peak_mbps: round2(peak_mbps.max(mbps)),
        fault_count,
        loaded_latency,
    }
}

fn is_timeout_io(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

#[allow(clippy::too_many_arguments)]
fn download_worker(
    target_ip: IpAddr,
    url: &ParsedUrl,
    tls_cfg: &Arc<ClientConfig>,
    bind: &BindOptions,
    deadline: Instant,
    max_bytes: u64,
    shared_bytes: &AtomicU64,
    conn_counter: &AtomicUsize,
    stop: &AtomicBool,
) -> bool {
    let mut worker_bytes = 0u64;
    let mut buf = vec![0u8; 65_536];
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {}\r\nAccept: */*\r\nConnection: keep-alive\r\n\r\n",
        url.path_and_query,
        url.host_header(),
        user_agent()
    );

    let mut stream: Option<HttpStream> = None;
    let mut recorded_socket = false;
    let mut had_real_error = false;

    while !stop.load(Ordering::Relaxed) && worker_bytes < max_bytes {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let rem = deadline.saturating_duration_since(now);

        if stream.is_none() {
            let mut connected = None;
            for attempt in 0..3 {
                let now_c = Instant::now();
                if now_c >= deadline || stop.load(Ordering::Relaxed) {
                    break;
                }
                let rem_c = deadline.saturating_duration_since(now_c);
                match HttpStream::connect(
                    target_ip,
                    url.port,
                    &url.host,
                    url.https,
                    tls_cfg,
                    bind,
                    rem_c.min(Duration::from_secs(4)),
                    rem_c.min(Duration::from_millis(3000)),
                ) {
                    Ok(s) => {
                        connected = Some(s);
                        break;
                    }
                    Err(_) if attempt < 2 => {
                        thread::sleep(Duration::from_millis(120 * (attempt + 1) as u64));
                    }
                    Err(_) => {}
                }
            }
            match connected {
                Some(s) => {
                    if !recorded_socket {
                        conn_counter.fetch_add(1, Ordering::Relaxed);
                        recorded_socket = true;
                    }
                    stream = Some(s);
                }
                None => {
                    if Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
                        had_real_error = true;
                    }
                    break;
                }
            }
        }

        let s = stream.as_mut().unwrap();
        s.set_io_timeout(Some(rem.min(Duration::from_millis(3000))));
        if s.write_all(req.as_bytes()).is_err() {
            stream = None;
            if Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
                had_real_error = true;
            }
            continue;
        }

        let head = match read_response_head(s) {
            Ok(h) => h,
            Err(ref e) if is_timeout_io(e) && (Instant::now() >= deadline || stop.load(Ordering::Relaxed)) => {
                break;
            }
            Err(_) => {
                stream = None;
                if Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
                    had_real_error = true;
                }
                continue;
            }
        };

        if !(200..300).contains(&head.status) {
            had_real_error = true;
            break;
        }

        let left_len = head.leftover.len() as u64;
        if left_len > 0 {
            worker_bytes += left_len;
            shared_bytes.fetch_add(left_len, Ordering::Relaxed);
        }

        let mut remaining_body = head
            .content_length
            .map(|cl| cl.saturating_sub(left_len));

        while !stop.load(Ordering::Relaxed) && worker_bytes < max_bytes {
            if let Some(0) = remaining_body {
                break;
            }
            let now2 = Instant::now();
            if now2 >= deadline {
                break;
            }
            let rto = deadline
                .saturating_duration_since(now2)
                .min(Duration::from_millis(400));
            s.set_read_timeout(Some(rto));

            let read_cap = match remaining_body {
                Some(rem_b) => (rem_b as usize).min(buf.len()),
                None => buf.len(),
            };
            match s.read(&mut buf[..read_cap]) {
                Ok(0) => {
                    stream = None;
                    break;
                }
                Ok(n) => {
                    let n64 = n as u64;
                    worker_bytes += n64;
                    shared_bytes.fetch_add(n64, Ordering::Relaxed);
                    if let Some(ref mut rem_b) = remaining_body {
                        *rem_b = rem_b.saturating_sub(n64);
                    }
                }
                Err(ref e) if is_timeout_io(e) => {
                    if Instant::now() >= deadline || stop.load(Ordering::Relaxed) {
                        break;
                    }
                }
                Err(_) => {
                    stream = None;
                    if Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
                        had_real_error = true;
                    }
                    break;
                }
            }
        }

        if head.close_after {
            stream = None;
        }
    }

    !had_real_error || worker_bytes > 0
}

#[allow(clippy::too_many_arguments)]
fn upload_worker(
    worker_id: usize,
    target_ip: IpAddr,
    url: &ParsedUrl,
    method: UploadMethod,
    tls_cfg: &Arc<ClientConfig>,
    bind: &BindOptions,
    deadline: Instant,
    max_bytes: u64,
    shared_bytes: &AtomicU64,
    conn_counter: &AtomicUsize,
    stop: &AtomicBool,
) -> bool {
    const CHUNK_PAYLOAD: usize = 65_536;
    // Non-compressible pseudo-random payload so transparent proxies/NICs cannot compress upload traffic
    let mut raw_payload = vec![0u8; CHUNK_PAYLOAD];
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15u64.wrapping_add(worker_id as u64);
    for b in &mut raw_payload {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }

    // Pre-framed HTTP/1.1 chunk: "10000\r\n" + 64 KiB + "\r\n"
    let mut chunk_frame = Vec::with_capacity(CHUNK_PAYLOAD + 16);
    chunk_frame.extend_from_slice(b"10000\r\n");
    chunk_frame.extend_from_slice(&raw_payload);
    chunk_frame.extend_from_slice(b"\r\n");

    let mut worker_bytes = 0u64;
    let mut recorded_socket = false;
    let mut had_real_error = false;

    match method {
        UploadMethod::PutChunked => {
            let mut connected = None;
            for attempt in 0..3 {
                let now = Instant::now();
                if now >= deadline || stop.load(Ordering::Relaxed) {
                    return true;
                }
                let rem = deadline.saturating_duration_since(now);
                match HttpStream::connect(
                    target_ip,
                    url.port,
                    &url.host,
                    url.https,
                    tls_cfg,
                    bind,
                    rem.min(Duration::from_secs(4)),
                    Duration::from_millis(500),
                ) {
                    Ok(s) => {
                        connected = Some(s);
                        break;
                    }
                    Err(_) if attempt < 2 => {
                        thread::sleep(Duration::from_millis(120 * (attempt + 1) as u64));
                    }
                    Err(_) => {}
                }
            }
            let Some(mut s) = connected else {
                return false;
            };
            conn_counter.fetch_add(1, Ordering::Relaxed);

            let hdr = format!(
                "PUT {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {}\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                url.path_and_query,
                url.host_header(),
                user_agent()
            );
            if s.write_all(hdr.as_bytes()).is_err() {
                return false;
            }

            while !stop.load(Ordering::Relaxed) && worker_bytes < max_bytes {
                let now2 = Instant::now();
                if now2 >= deadline {
                    break;
                }
                let wto = deadline
                    .saturating_duration_since(now2)
                    .min(Duration::from_millis(400));
                s.set_write_timeout(Some(wto));

                match s.write_all(&chunk_frame) {
                    Ok(()) => {
                        let n64 = CHUNK_PAYLOAD as u64;
                        worker_bytes += n64;
                        shared_bytes.fetch_add(n64, Ordering::Relaxed);
                    }
                    Err(ref e) if is_timeout_io(e) => {
                        if Instant::now() >= deadline || stop.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                    Err(_) => {
                        if Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
                            had_real_error = true;
                        }
                        break;
                    }
                }
            }
            // Best-effort clean chunked trailer
            s.set_write_timeout(Some(Duration::from_millis(200)));
            let _ = s.write_all(b"0\r\n\r\n");
            let _ = s.flush();
        }
        UploadMethod::PostFixed => {
            // Fixed-size 8 MiB POST loop (ideal for Cloudflare speed.cloudflare.com/__up)
            const POST_SIZE: u64 = 8 * 1024 * 1024;
            let mut stream: Option<HttpStream> = None;

            while !stop.load(Ordering::Relaxed) && worker_bytes < max_bytes {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let rem = deadline.saturating_duration_since(now);
                if stream.is_none() {
                    match HttpStream::connect(
                        target_ip,
                        url.port,
                        &url.host,
                        url.https,
                        tls_cfg,
                        bind,
                        rem.min(Duration::from_secs(4)),
                        Duration::from_millis(500),
                    ) {
                        Ok(s) => {
                            if !recorded_socket {
                                conn_counter.fetch_add(1, Ordering::Relaxed);
                                recorded_socket = true;
                            }
                            stream = Some(s);
                        }
                        Err(_) => {
                            had_real_error = true;
                            break;
                        }
                    }
                }

                let this_len = POST_SIZE.min(max_bytes - worker_bytes);
                let s = stream.as_mut().unwrap();
                let hdr = format!(
                    "POST {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                    url.path_and_query,
                    url.host_header(),
                    user_agent(),
                    this_len
                );
                if s.write_all(hdr.as_bytes()).is_err() {
                    stream = None;
                    continue;
                }

                let mut sent = 0u64;
                let mut aborted = false;
                while sent < this_len && !stop.load(Ordering::Relaxed) {
                    let now2 = Instant::now();
                    if now2 >= deadline {
                        aborted = true;
                        break;
                    }
                    s.set_write_timeout(Some(
                        deadline
                            .saturating_duration_since(now2)
                            .min(Duration::from_millis(400)),
                    ));
                    let chunk = ((this_len - sent) as usize).min(raw_payload.len());
                    match s.write_all(&raw_payload[..chunk]) {
                        Ok(()) => {
                            let c64 = chunk as u64;
                            sent += c64;
                            worker_bytes += c64;
                            shared_bytes.fetch_add(c64, Ordering::Relaxed);
                        }
                        Err(ref e) if is_timeout_io(e) => {
                            if Instant::now() >= deadline || stop.load(Ordering::Relaxed) {
                                aborted = true;
                                break;
                            }
                        }
                        Err(_) => {
                            stream = None;
                            aborted = true;
                            break;
                        }
                    }
                }
                if aborted {
                    break;
                }
                if let Some(ref mut s2) = stream {
                    s2.set_read_timeout(Some(Duration::from_millis(1000)));
                    match read_response_head(s2) {
                        Ok(head) => {
                            let _ = crate::net::read_small_body(s2, &head, 4096);
                            if head.close_after {
                                stream = None;
                            }
                        }
                        Err(_) => stream = None,
                    }
                }
            }
        }
    }

    !had_real_error || worker_bytes > 0
}

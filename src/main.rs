mod config;
mod endpoint;
mod latency;
mod metadata;
mod multi_wan;
mod net;
mod render;
mod stats;
mod transfer;

use std::env;
use std::process;
use std::time::Instant;

use config::{format_help, parse_args, Lang, ParseOutcome, VERSION};
use endpoint::{discover_endpoints, probe_single, CandidateEndpoint};
use latency::measure_idle_latency;
use metadata::fetch_client_metadata;
use multi_wan::run_multi_wan;
use net::{build_tls_config, BindOptions, ParsedUrl};
use render::{FullReport, Ui};
use stats::compute_bufferbloat_grade;
use transfer::{run_round, Direction, RoundResult, RoundSpec};

fn main() {
    let outcome = match parse_args(env::args()) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            process::exit(1);
        }
    };

    let cfg = match outcome {
        ParseOutcome::Help(lang) => {
            print!("{}", format_help(lang));
            return;
        }
        ParseOutcome::Version => {
            println!("inetspeed-rs {VERSION}");
            return;
        }
        ParseOutcome::Run(c) => c,
    };

    let started = Instant::now();
    let ui = Ui::new(cfg.lang, cfg.json);
    ui.banner(&cfg);

    let dl_url = match ParsedUrl::parse(&cfg.dl_url) {
        Ok(u) => u,
        Err(e) => fail(&e),
    };
    let ul_url = match ParsedUrl::parse(&cfg.ul_url) {
        Ok(u) => u,
        Err(e) => fail(&e),
    };
    let lat_url = match ParsedUrl::parse(&cfg.latency_url) {
        Ok(u) => u,
        Err(e) => fail(&e),
    };

    let tls_cfg = match build_tls_config() {
        Ok(c) => c,
        Err(e) => fail(&e),
    };

    let bind = BindOptions {
        iface: cfg.iface.clone(),
        bind_ip: cfg.bind_ip,
    };

    // 1. Client metadata (optional, skipped under --no-metadata)
    let client_meta = fetch_client_metadata(cfg.metadata, &tls_cfg, &bind);
    ui.print_client_meta(&client_meta);

    // 2. Endpoint discovery or pinned IP
    let (candidates, selected): (Vec<CandidateEndpoint>, CandidateEndpoint) =
        if let Some(pinned_ip) = cfg.endpoint {
            ui.status("正在探测指定节点...", "Probing pinned endpoint...");
            let ep = probe_single(pinned_ip, "pinned", &lat_url, &tls_cfg, &bind);
            if ep.status != "ok" {
                fail(&format!(
                    "pinned endpoint {pinned_ip} unreachable: {}",
                    ep.error.as_deref().unwrap_or("unknown error")
                ));
            }
            (vec![ep.clone()], ep)
        } else {
            ui.status(
                "正在通过 DoH / DNS 发现并探测节点...",
                "Discovering and probing endpoints via DoH / DNS...",
            );
            let found = discover_endpoints(&lat_url, cfg.ip_family, &tls_cfg, &bind);
            match ui.select_endpoint_interactive(&found, cfg.non_interactive) {
                Some(ep) => (found, ep),
                None => fail("no reachable speedtest endpoint found (try -4 or --endpoint <ip>)"),
            }
        };

    ui.print_selected_endpoint(&selected, &lat_url.host);

    // 3. Multi-WAN parallel per-interface mode (`--ifaces wan1,wan2,...`)
    if !cfg.ifaces.is_empty() {
        ui.status(
            "正在并发测试多条 WAN 出口带宽...",
            "Running parallel per-WAN speedtests...",
        );
        let mw = run_multi_wan(&cfg, selected.ip, &dl_url, &ul_url, &lat_url, &tls_cfg);
        let total_bytes: u64 = mw.wans.iter().map(|w| w.dl_bytes + w.ul_bytes).sum();
        let duration_ms = started.elapsed().as_millis() as u64;
        let all_failed = mw.wans.iter().all(|w| w.status != "ok");
        let exit_code = if all_failed { 1 } else { 0 };

        if cfg.json {
            let report = FullReport {
                schema_version: 1,
                engine: format!("inetspeed-rs/{VERSION}"),
                config: cfg,
                candidates,
                selected_endpoint: selected,
                client_meta,
                idle_latency: None,
                rounds: Vec::new(),
                bufferbloat: None,
                multi_wan: Some(mw),
                total_bytes,
                duration_ms,
                exit_code,
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string())
            );
        } else {
            ui.print_multi_wan(&mw);
            ui.footer(total_bytes, duration_ms);
        }
        process::exit(exit_code);
    }

    // 4. Standard speedtest flow: Idle latency -> Download rounds -> Upload rounds
    ui.status("正在采样空载延迟...", "Measuring idle latency...");
    let idle = measure_idle_latency(
        selected.ip,
        &lat_url,
        cfg.latency_count,
        &tls_cfg,
        &bind,
    );
    ui.print_idle_latency(&idle);

    let mut plan: Vec<(String, Direction, usize)> = Vec::new();
    let label = |zh: &str, en: &str| -> String {
        match cfg.lang {
            Lang::Zh => zh.to_string(),
            Lang::En => en.to_string(),
        }
    };

    if !cfg.upload_only {
        if !cfg.skip_single {
            plan.push((label("下载 (单线程)", "Download (1t)"), Direction::Download, 1));
        }
        if cfg.threads > 1 || cfg.skip_single {
            let t = cfg.threads;
            plan.push((
                match cfg.lang {
                    Lang::Zh => format!("下载 ({t} 线程)"),
                    Lang::En => format!("Download ({t}t)"),
                },
                Direction::Download,
                t,
            ));
        }
    }
    if !cfg.download_only {
        if !cfg.skip_single {
            plan.push((label("上传 (单线程)", "Upload (1t)"), Direction::Upload, 1));
        }
        if cfg.threads > 1 || cfg.skip_single {
            let t = cfg.threads;
            plan.push((
                match cfg.lang {
                    Lang::Zh => format!("上传 ({t} 线程)"),
                    Lang::En => format!("Upload ({t}t)"),
                },
                Direction::Upload,
                t,
            ));
        }
    }

    let mut rounds: Vec<RoundResult> = Vec::with_capacity(plan.len());
    for (name, dir, threads) in plan {
        let (url, raw_url) = match dir {
            Direction::Download => (&dl_url, cfg.dl_url.as_str()),
            Direction::Upload => (&ul_url, cfg.ul_url.as_str()),
        };
        let spec = RoundSpec {
            name: name.clone(),
            direction: dir,
            threads,
            url,
            raw_url,
            latency_url: &lat_url,
            target_ip: selected.ip,
            upload_method: cfg.upload_method,
            timeout_seconds: cfg.timeout_seconds,
            max_bytes_per_thread: cfg.max_bytes,
            tls_cfg: &tls_cfg,
            bind: &bind,
            measure_loaded_latency: true,
        };
        let res = run_round(&spec, |elapsed, inst, avg| {
            ui.progress_line(&name, elapsed, cfg.timeout_seconds, inst, avg);
        });
        ui.print_round_done(&res);
        rounds.push(res);
    }

    // Use the highest-concurrency download & upload rounds for Bufferbloat grading
    let dl_loaded = rounds
        .iter()
        .rev()
        .find(|r| r.direction == Direction::Download)
        .map(|r| &r.loaded_latency);
    let ul_loaded = rounds
        .iter()
        .rev()
        .find(|r| r.direction == Direction::Upload)
        .map(|r| &r.loaded_latency);
    let bufferbloat = compute_bufferbloat_grade(&idle, dl_loaded, ul_loaded);

    let total_bytes: u64 = rounds.iter().map(|r| r.total_bytes).sum();
    let duration_ms = started.elapsed().as_millis() as u64;
    let exit_code = if rounds.iter().all(|r| r.status == "failed") {
        1
    } else if rounds.iter().any(|r| r.status != "ok") {
        2
    } else {
        0
    };

    if cfg.json {
        let report = FullReport {
            schema_version: 1,
            engine: format!("inetspeed-rs/{VERSION}"),
            config: cfg,
            candidates,
            selected_endpoint: selected,
            client_meta,
            idle_latency: Some(idle),
            rounds,
            bufferbloat,
            multi_wan: None,
            total_bytes,
            duration_ms,
            exit_code,
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string())
        );
    } else {
        if let Some(ref bb) = bufferbloat {
            ui.print_bufferbloat(bb);
        }
        ui.footer(total_bytes, duration_ms);
    }

    process::exit(exit_code);
}

fn fail(msg: &str) -> ! {
    eprintln!("error: {msg}");
    process::exit(1);
}

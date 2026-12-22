use std::io::{self, IsTerminal, Write};

use serde::Serialize;

use crate::config::{Config, Lang, VERSION};
use crate::endpoint::CandidateEndpoint;
use crate::metadata::ClientMeta;
use crate::multi_wan::MultiWanReport;
use crate::stats::{BufferbloatGrade, LatencySummary};
use crate::transfer::RoundResult;

#[derive(Serialize)]
pub struct FullReport {
    pub schema_version: u32,
    pub engine: String,
    pub config: Config,
    pub candidates: Vec<CandidateEndpoint>,
    pub selected_endpoint: CandidateEndpoint,
    pub client_meta: ClientMeta,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_latency: Option<LatencySummary>,
    pub rounds: Vec<RoundResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bufferbloat: Option<BufferbloatGrade>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multi_wan: Option<MultiWanReport>,
    pub total_bytes: u64,
    pub duration_ms: u64,
    pub exit_code: i32,
}

pub struct Ui {
    lang: Lang,
    silent: bool,
    tty: bool,
}

impl Ui {
    pub fn new(lang: Lang, json_mode: bool) -> Self {
        Self {
            lang,
            silent: json_mode,
            tty: !json_mode && io::stdout().is_terminal(),
        }
    }

    fn t<'a>(&self, zh: &'a str, en: &'a str) -> &'a str {
        match self.lang {
            Lang::Zh => zh,
            Lang::En => en,
        }
    }

    pub fn banner(&self, cfg: &Config) {
        if self.silent {
            return;
        }
        let bind_info = if let Some(ref dev) = cfg.iface {
            format!(" | iface={dev}")
        } else if !cfg.ifaces.is_empty() {
            format!(" | ifaces={}", cfg.ifaces.join(","))
        } else if let Some(ip) = cfg.bind_ip {
            format!(" | bind={ip}")
        } else {
            String::new()
        };
        println!(
            "\x1b[1;36m━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━\x1b[0m"
        );
        println!(
            " \x1b[1;37minetspeed-rs\x1b[0m \x1b[90mv{VERSION} (Rust · per-thread independent TCP HTTP/1.1)\x1b[0m"
        );
        println!(
            " \x1b[90mthreads={} | timeout={}s | max={}{}\x1b[0m",
            cfg.threads, cfg.timeout_seconds, cfg.max_label, bind_info
        );
        println!(
            "\x1b[1;36m━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━\x1b[0m"
        );
    }

    pub fn status(&self, zh: &str, en: &str) {
        if self.silent {
            return;
        }
        println!("\x1b[36m▸\x1b[0m {}", self.t(zh, en));
    }

    pub fn print_client_meta(&self, meta: &ClientMeta) {
        if self.silent || meta.status != "ok" {
            return;
        }
        let ip = meta.ip.as_deref().unwrap_or("-");
        let org = meta.org.as_deref().unwrap_or("-");
        let loc = match (meta.city.as_deref(), meta.country.as_deref()) {
            (Some(c), Some(co)) => format!("{c}, {co}"),
            (None, Some(co)) => co.to_string(),
            _ => "-".to_string(),
        };
        println!(
            "  {} \x1b[1m{ip}\x1b[0m \x1b[90m({org} · {loc})\x1b[0m",
            self.t("本机网络:", "Client:  ")
        );
    }

    pub fn select_endpoint_interactive(
        &self,
        candidates: &[CandidateEndpoint],
        non_interactive: bool,
    ) -> Option<CandidateEndpoint> {
        let healthy: Vec<&CandidateEndpoint> =
            candidates.iter().filter(|c| c.status == "ok").collect();
        if healthy.is_empty() {
            return None;
        }
        if non_interactive || self.silent || !io::stdin().is_terminal() || healthy.len() == 1 {
            return Some(healthy[0].clone());
        }

        println!(
            "\n {}",
            self.t(
                "可用测速节点（按延迟排序）:",
                "Available endpoints (sorted by RTT):"
            )
        );
        for (idx, c) in healthy.iter().enumerate() {
            let rtt = c
                .rtt_ms
                .map(|r| format!("{r:.2} ms"))
                .unwrap_or_else(|| "-".to_string());
            println!(
                "  \x1b[1;33m[{:>2}]\x1b[0m {:<39} \x1b[32m{:>10}\x1b[0m  \x1b[90m({})\x1b[0m",
                idx + 1,
                c.ip,
                rtt,
                c.source
            );
        }
        print!(
            " {} [1-{} {} 1]: ",
            self.t("请选择节点编号", "Select endpoint"),
            healthy.len(),
            self.t("默认", "default")
        );
        let _ = io::stdout().flush();

        let mut line = String::new();
        if io::stdin().read_line(&mut line).is_ok() {
            let t = line.trim();
            if let Ok(n) = t.parse::<usize>() {
                if n >= 1 && n <= healthy.len() {
                    return Some(healthy[n - 1].clone());
                }
            }
        }
        Some(healthy[0].clone())
    }

    pub fn print_selected_endpoint(&self, ep: &CandidateEndpoint, host: &str) {
        if self.silent {
            return;
        }
        let rtt = ep
            .rtt_ms
            .map(|r| format!("{r:.2} ms"))
            .unwrap_or_else(|| "pinned".to_string());
        println!(
            "  {} \x1b[1;32m{}\x1b[0m \x1b[90m({host} · RTT {rtt} · {})\x1b[0m",
            self.t("选定节点:", "Endpoint:"),
            ep.ip,
            ep.source
        );
    }

    pub fn print_idle_latency(&self, lat: &LatencySummary) {
        if self.silent {
            return;
        }
        if lat.status != "ok" {
            println!(
                "  {} \x1b[33m{}\x1b[0m",
                self.t("空载延迟:", "Idle RTT:"),
                self.t("不可用", "unavailable")
            );
            return;
        }
        println!(
            "  {} \x1b[1;32m{:.2} ms\x1b[0m \x1b[90m(avg {:.2} / min {:.2} / p95 {:.2} / max {:.2} / jitter {:.2} ms, n={})\x1b[0m",
            self.t("空载延迟:", "Idle RTT:"),
            lat.median_ms,
            lat.avg_ms,
            lat.min_ms,
            lat.p95_ms,
            lat.max_ms,
            lat.jitter_ms,
            lat.samples
        );
        println!();
    }

    pub fn progress_line(&self, label: &str, elapsed_s: f64, total_s: u64, inst_mbps: f64, avg_mbps: f64) {
        if self.silent || !self.tty {
            return;
        }
        let pct = (elapsed_s / (total_s.max(1) as f64)).clamp(0.0, 1.0);
        let width = 22usize;
        let filled = ((pct * (width as f64)).round() as usize).min(width);
        let bar: String = "█".repeat(filled) + &"░".repeat(width - filled);
        print!(
            "\r  {:<18} \x1b[36m[{}]\x1b[0m {:>4.1}s | \x1b[1;37m{:>7.2} Mbps\x1b[0m \x1b[90m(avg {:>6.2})\x1b[0m  ",
            label, bar, elapsed_s, inst_mbps, avg_mbps
        );
        let _ = io::stdout().flush();
    }

    pub fn print_round_done(&self, r: &RoundResult) {
        if self.silent {
            return;
        }
        if self.tty {
            print!("\r\x1b[2K");
        }
        let ll = if r.loaded_latency.status == "ok" {
            format!(
                "RTT {:.1}ms (p95 {:.1})",
                r.loaded_latency.median_ms, r.loaded_latency.p95_ms
            )
        } else {
            "RTT -".to_string()
        };
        let mb = (r.total_bytes as f64) / 1_000_000.0;
        let color = if r.status == "ok" {
            "\x1b[1;32m"
        } else if r.status == "degraded" {
            "\x1b[1;33m"
        } else {
            "\x1b[1;31m"
        };
        println!(
            "  {:<18} {}{:>8.2} Mbps\x1b[0m  \x1b[90mpeak {:>7.2} | {:>7.1} MB | {} TCP | {}\x1b[0m",
            r.name, color, r.mbps, r.peak_mbps, mb, r.independent_tcp_sockets, ll
        );
    }

    pub fn print_bufferbloat(&self, bb: &BufferbloatGrade) {
        if self.silent {
            return;
        }
        let color = match bb.grade.as_str() {
            "A+" | "A" => "\x1b[1;32m",
            "B" => "\x1b[1;36m",
            "C" => "\x1b[1;33m",
            _ => "\x1b[1;31m",
        };
        let dl_s = bb
            .dl_delta_ms
            .map(|d| format!("+{d:.1}ms"))
            .unwrap_or_else(|| "-".to_string());
        let ul_s = bb
            .ul_delta_ms
            .map(|d| format!("+{d:.1}ms"))
            .unwrap_or_else(|| "-".to_string());
        println!(
            "\n  {} {}{}\x1b[0m  \x1b[90m(idle {:.1}ms | DL {} | UL {})\x1b[0m",
            self.t("缓冲膨胀评级 (Bufferbloat):", "Bufferbloat Grade:        "),
            color,
            bb.grade,
            bb.idle_median_ms,
            dl_s,
            ul_s
        );
    }

    pub fn print_multi_wan(&self, report: &MultiWanReport) {
        if self.silent {
            return;
        }
        println!(
            "\n  \x1b[1;37m{}\x1b[0m \x1b[90m({} WANs, {} threads/WAN, {}s)\x1b[0m",
            self.t("多 WAN 并发逐线测速结果:", "Multi-WAN Parallel Breakdown:"),
            report.wans.len(),
            report.threads_per_wan,
            report.timeout_seconds
        );
        println!(
            "  {:<12} {:>10} {:>12} {:>12} {:>8}",
            "WAN", "Idle RTT", "Download", "Upload", "Status"
        );
        println!("  {}", "─".repeat(58));
        for w in &report.wans {
            let rtt = if w.idle_latency.status == "ok" {
                format!("{:.1} ms", w.idle_latency.median_ms)
            } else {
                "-".to_string()
            };
            let dl = w
                .dl_mbps
                .map(|v| format!("{v:.2} Mbps"))
                .unwrap_or_else(|| "-".to_string());
            let ul = w
                .ul_mbps
                .map(|v| format!("{v:.2} Mbps"))
                .unwrap_or_else(|| "-".to_string());
            println!(
                "  {:<12} {:>10} \x1b[1;32m{:>12}\x1b[0m \x1b[1;36m{:>12}\x1b[0m {:>8}",
                w.iface, rtt, dl, ul, w.status
            );
        }
        println!("  {}", "─".repeat(58));
        println!(
            "  {:<12} {:>10} \x1b[1;33m{:>12}\x1b[0m \x1b[1;33m{:>12}\x1b[0m",
            self.t("聚合总计", "TOTAL"),
            "",
            format!("{:.2} Mbps", report.total_dl_mbps),
            format!("{:.2} Mbps", report.total_ul_mbps)
        );
    }

    pub fn footer(&self, total_bytes: u64, duration_ms: u64) {
        if self.silent {
            return;
        }
        let mb = (total_bytes as f64) / 1_000_000.0;
        println!(
            "\x1b[90m  {} {:.1} MB | {} {:.2}s\x1b[0m",
            self.t("总消耗流量:", "Total Data:"),
            mb,
            self.t("耗时:", "Elapsed:"),
            (duration_ms as f64) / 1000.0
        );
    }
}

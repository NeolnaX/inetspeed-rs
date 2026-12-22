use std::env;
use std::net::IpAddr;

use serde::Serialize;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub const APPLE_DL_URL: &str = "https://mensura.cdn-apple.com/api/v1/gm/large";
pub const APPLE_UL_URL: &str = "https://mensura.cdn-apple.com/api/v1/gm/slurp";
pub const APPLE_LATENCY_URL: &str = "https://mensura.cdn-apple.com/api/v1/gm/small";

pub const CF_DL_URL: &str = "https://speed.cloudflare.com/__down?bytes=25000000";
pub const CF_UL_URL: &str = "https://speed.cloudflare.com/__up";
pub const CF_LATENCY_URL: &str = "https://speed.cloudflare.com/__down?bytes=1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    Zh,
    En,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum IpFamily {
    Any,
    V4,
    V6,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    Apple,
    Cloudflare,
    Custom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum UploadMethod {
    PutChunked,
    PostFixed,
}

#[derive(Clone, Debug, Serialize)]
pub struct Config {
    pub lang: Lang,
    pub preset: Preset,
    pub dl_url: String,
    pub ul_url: String,
    pub latency_url: String,
    pub upload_method: UploadMethod,
    pub max_label: String,
    pub max_bytes: u64,
    pub timeout_seconds: u64,
    pub threads: usize,
    pub latency_count: usize,
    pub json: bool,
    pub non_interactive: bool,
    pub endpoint: Option<IpAddr>,
    pub metadata: bool,
    pub download_only: bool,
    pub upload_only: bool,
    pub skip_single: bool,
    pub ip_family: IpFamily,
    pub iface: Option<String>,
    pub ifaces: Vec<String>,
    pub bind_ip: Option<IpAddr>,
}

#[derive(Debug)]
pub enum ParseOutcome {
    Run(Config),
    Help(Lang),
    Version,
}

pub fn detect_default_lang() -> Lang {
    for var in ["SPEEDTEST_LANG", "LC_ALL", "LC_MESSAGES", "LANGUAGE", "LANG"] {
        if let Ok(v) = env::var(var) {
            let low = v.trim().to_ascii_lowercase();
            if !low.is_empty() {
                if low.starts_with("zh") {
                    return Lang::Zh;
                }
                return Lang::En;
            }
        }
    }
    Lang::En
}

pub fn parse_size_bytes(raw: &str) -> Result<u64, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("empty size value".to_string());
    }
    let idx = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (num_str, unit_str) = s.split_at(idx);
    let num: f64 = num_str
        .parse()
        .map_err(|_| format!("invalid size number: '{raw}'"))?;
    if !num.is_finite() || num <= 0.0 {
        return Err(format!("size must be positive: '{raw}'"));
    }
    let mult: f64 = match unit_str.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "k" | "kb" => 1_000.0,
        "ki" | "kib" => 1024.0,
        "m" | "mb" => 1_000_000.0,
        "mi" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" => 1_000_000_000.0,
        "gi" | "gib" => 1024.0 * 1024.0 * 1024.0,
        other => return Err(format!("unknown size unit '{other}' in '{raw}'")),
    };
    let bytes = num * mult;
    if bytes > (u64::MAX as f64) {
        return Err(format!("size overflow: '{raw}'"));
    }
    Ok(bytes.round() as u64)
}

pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<ParseOutcome, String> {
    let mut lang = detect_default_lang();
    let mut preset = Preset::Apple;
    let mut dl_url = env::var("DL_URL").unwrap_or_else(|_| APPLE_DL_URL.to_string());
    let mut ul_url = env::var("UL_URL").unwrap_or_else(|_| APPLE_UL_URL.to_string());
    let mut latency_url = env::var("LATENCY_URL").unwrap_or_else(|_| APPLE_LATENCY_URL.to_string());
    let mut custom_url_set = env::var("DL_URL").is_ok()
        || env::var("UL_URL").is_ok()
        || env::var("LATENCY_URL").is_ok();
    let mut upload_method = UploadMethod::PutChunked;

    let mut max_label = env::var("MAX").unwrap_or_else(|_| "2G".to_string());
    let mut timeout_seconds: u64 = env::var("TIMEOUT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10);
    let mut threads: usize = env::var("THREADS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4);
    let mut latency_count: usize = env::var("LATENCY_COUNT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);

    let mut json = false;
    let mut non_interactive = false;
    let mut endpoint: Option<IpAddr> = None;
    let mut metadata = true;
    let mut download_only = false;
    let mut upload_only = false;
    let mut skip_single = false;
    let mut ip_family = IpFamily::Any;
    let mut iface: Option<String> = None;
    let mut ifaces: Vec<String> = Vec::new();
    let mut bind_ip: Option<IpAddr> = None;

    let mut it = args.into_iter();
    let _bin = it.next();

    while let Some(arg) = it.next() {
        let (flag, inline_val) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with('-') => (k.to_string(), Some(v.to_string())),
            _ => (arg, None),
        };
        let mut need_val = |name: &str| -> Result<String, String> {
            if let Some(v) = inline_val.clone() {
                Ok(v)
            } else {
                it.next()
                    .ok_or_else(|| format!("missing value for {name}"))
            }
        };

        match flag.as_str() {
            "-h" | "--help" | "help" => return Ok(ParseOutcome::Help(lang)),
            "-v" | "--version" | "version" => return Ok(ParseOutcome::Version),
            "--lang" => {
                let v = need_val("--lang")?.to_ascii_lowercase();
                lang = if v.starts_with("zh") {
                    Lang::Zh
                } else {
                    Lang::En
                };
            }
            "--preset" => {
                let v = need_val("--preset")?.to_ascii_lowercase();
                match v.as_str() {
                    "apple" => {
                        preset = Preset::Apple;
                        dl_url = APPLE_DL_URL.to_string();
                        ul_url = APPLE_UL_URL.to_string();
                        latency_url = APPLE_LATENCY_URL.to_string();
                        upload_method = UploadMethod::PutChunked;
                        custom_url_set = false;
                    }
                    "cloudflare" | "cf" => {
                        preset = Preset::Cloudflare;
                        dl_url = CF_DL_URL.to_string();
                        ul_url = CF_UL_URL.to_string();
                        latency_url = CF_LATENCY_URL.to_string();
                        upload_method = UploadMethod::PostFixed;
                        custom_url_set = false;
                    }
                    other => {
                        return Err(format!(
                            "unknown preset '{other}', expected 'apple' or 'cloudflare'"
                        ));
                    }
                }
            }
            "--dl-url" => {
                dl_url = need_val("--dl-url")?;
                custom_url_set = true;
            }
            "--ul-url" => {
                ul_url = need_val("--ul-url")?;
                custom_url_set = true;
            }
            "--latency-url" => {
                latency_url = need_val("--latency-url")?;
                custom_url_set = true;
            }
            "--max" => {
                max_label = need_val("--max")?;
            }
            "--timeout" | "-T" => {
                let v = need_val("--timeout")?;
                timeout_seconds = v
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --timeout: '{v}'"))?;
            }
            "--threads" | "-t" => {
                let v = need_val("--threads")?;
                threads = v
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --threads: '{v}'"))?;
            }
            "--latency-count" => {
                let v = need_val("--latency-count")?;
                latency_count = v
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --latency-count: '{v}'"))?;
            }
            "--json" | "-j" => json = true,
            "--non-interactive" | "-y" => non_interactive = true,
            "--no-metadata" => metadata = false,
            "--download-only" | "-d" => download_only = true,
            "--upload-only" | "-u" => upload_only = true,
            "--skip-single" | "-s" => skip_single = true,
            "-4" | "--ipv4" => ip_family = IpFamily::V4,
            "-6" | "--ipv6" => ip_family = IpFamily::V6,
            "--endpoint" | "-e" => {
                let v = need_val("--endpoint")?;
                let ip: IpAddr = v
                    .trim()
                    .trim_matches(|c| c == '[' || c == ']')
                    .parse()
                    .map_err(|_| format!("invalid --endpoint IP: '{v}'"))?;
                endpoint = Some(ip);
            }
            "--iface" | "-I" => {
                let v = need_val("--iface")?;
                if !v.trim().is_empty() {
                    iface = Some(v.trim().to_string());
                }
            }
            "--ifaces" => {
                let v = need_val("--ifaces")?;
                for part in v.split(',') {
                    let p = part.trim();
                    if !p.is_empty() {
                        ifaces.push(p.to_string());
                    }
                }
            }
            "--bind" | "-b" => {
                let v = need_val("--bind")?;
                let ip: IpAddr = v
                    .trim()
                    .parse()
                    .map_err(|_| format!("invalid --bind IP: '{v}'"))?;
                bind_ip = Some(ip);
            }
            other => return Err(format!("unknown argument: '{other}' (use --help)")),
        }
    }

    if custom_url_set {
        preset = Preset::Custom;
    }
    if download_only && upload_only {
        return Err("cannot combine --download-only and --upload-only".to_string());
    }
    if !(1..=120).contains(&timeout_seconds) {
        return Err("--timeout must be between 1 and 120 seconds".to_string());
    }
    if !(1..=64).contains(&threads) {
        return Err("--threads must be between 1 and 64".to_string());
    }
    if !(1..=100).contains(&latency_count) {
        return Err("--latency-count must be between 1 and 100".to_string());
    }
    if iface.is_some() && !ifaces.is_empty() {
        return Err("cannot combine --iface and --ifaces".to_string());
    }
    let max_bytes = parse_size_bytes(&max_label)?;

    Ok(ParseOutcome::Run(Config {
        lang,
        preset,
        dl_url,
        ul_url,
        latency_url,
        upload_method,
        max_label,
        max_bytes,
        timeout_seconds,
        threads,
        latency_count,
        json,
        non_interactive,
        endpoint,
        metadata,
        download_only,
        upload_only,
        skip_single,
        ip_family,
        iface,
        ifaces,
        bind_ip,
    }))
}

pub fn format_help(lang: Lang) -> String {
    match lang {
        Lang::Zh => format!(
            "inetspeed v{VERSION} — 轻量纯 Rust 多连接 / 多线聚合测速工具\n\
\n\
用法:\n\
  inetspeed [选项]\n\
\n\
核心选项:\n\
  -h, --help                    显示帮助信息\n\
  -v, --version                 显示版本号\n\
  --lang zh|en                  输出语言（默认自动检测环境变量）\n\
  --preset apple|cloudflare     测速预设源（默认 apple: mensura.cdn-apple.com）\n\
  --dl-url URL                  自定义下载测速 URL\n\
  --ul-url URL                  自定义上传测速 URL\n\
  --latency-url URL             自定义延迟探测 URL\n\
  -t, --threads N               多线程并发连接数，每线程独立 TCP（1-64，默认 4）\n\
  -T, --timeout SECONDS         单轮测速时长（秒，1-120，默认 10）\n\
  --max SIZE                    单线程流量上限，如 500M / 2G / 1GiB（默认 2G）\n\
  --latency-count N             空载延迟采样次数（1-100，默认 20）\n\
  -d, --download-only           仅测试下载\n\
  -u, --upload-only             仅测试上传\n\
  -s, --skip-single             跳过单线程轮次，仅跑多线程叠加测速\n\
\n\
多线 / 路由器增强:\n\
  -4, --ipv4                    仅使用 IPv4 节点\n\
  -6, --ipv6                    仅使用 IPv6 节点\n\
  -e, --endpoint IP             指定固定测速节点 IP，跳过节点发现\n\
  -I, --iface DEV               绑定单个出口网卡（Linux SO_BINDTODEVICE，如 eth1）\n\
  --ifaces DEV1,DEV2,...        多 WAN 并发逐线测速并输出逐线明细 + 聚合带宽\n\
  -b, --bind IP                 绑定本地源 IP\n\
  -y, --non-interactive         自动选择最低延迟节点（无交互）\n\
  --no-metadata                 跳过客户端 IP / ASN 信息查询\n\
  -j, --json                    输出单个 JSON 文档到 stdout\n\
\n\
环境变量:\n\
  DL_URL, UL_URL, LATENCY_URL, MAX, TIMEOUT, THREADS, LATENCY_COUNT, SPEEDTEST_LANG\n"
        ),
        Lang::En => format!(
            "inetspeed v{VERSION} — Lightweight pure-Rust multi-connection & multi-WAN speedtest CLI\n\
\n\
Usage:\n\
  inetspeed [OPTIONS]\n\
\n\
Core Options:\n\
  -h, --help                    Show this help message\n\
  -v, --version                 Show version\n\
  --lang zh|en                  Output language (auto-detected by default)\n\
  --preset apple|cloudflare     Speedtest endpoint preset (default: apple)\n\
  --dl-url URL                  Custom download URL\n\
  --ul-url URL                  Custom upload URL\n\
  --latency-url URL             Custom latency probe URL\n\
  -t, --threads N               Concurrent worker threads, 1 independent TCP per thread (1-64, default: 4)\n\
  -T, --timeout SECONDS         Duration per test round in seconds (1-120, default: 10)\n\
  --max SIZE                    Per-thread byte cap, e.g. 500M / 2G / 1GiB (default: 2G)\n\
  --latency-count N             Idle latency sample count (1-100, default: 20)\n\
  -d, --download-only           Run download rounds only\n\
  -u, --upload-only             Run upload rounds only\n\
  -s, --skip-single             Skip single-thread rounds (multi-thread only)\n\
\n\
Multi-WAN / Router Options:\n\
  -4, --ipv4                    Force IPv4 endpoints only\n\
  -6, --ipv6                    Force IPv6 endpoints only\n\
  -e, --endpoint IP             Pin a specific server IP and skip discovery\n\
  -I, --iface DEV               Bind to a specific network interface (Linux SO_BINDTODEVICE)\n\
  --ifaces DEV1,DEV2,...        Run parallel per-WAN speedtest across multiple interfaces\n\
  -b, --bind IP                 Bind to a specific local source IP\n\
  -y, --non-interactive         Auto-select lowest-RTT endpoint without prompting\n\
  --no-metadata                 Skip client IP / ASN metadata lookup\n\
  -j, --json                    Output a single JSON document to stdout\n\
\n\
Environment Variables:\n\
  DL_URL, UL_URL, LATENCY_URL, MAX, TIMEOUT, THREADS, LATENCY_COUNT, SPEEDTEST_LANG\n"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_human_sizes() {
        assert_eq!(parse_size_bytes("2G").unwrap(), 2_000_000_000);
        assert_eq!(parse_size_bytes("500M").unwrap(), 500_000_000);
        assert_eq!(parse_size_bytes("1GiB").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_size_bytes("512KiB").unwrap(), 512 * 1024);
        assert!(parse_size_bytes("0G").is_err());
        assert!(parse_size_bytes("abc").is_err());
    }

    #[test]
    fn parses_cli_flags_and_presets() {
        let out = parse_args(vec![
            "inetspeed".into(),
            "--preset".into(),
            "cloudflare".into(),
            "-t".into(),
            "16".into(),
            "-T".into(),
            "8".into(),
            "-4".into(),
            "-d".into(),
            "-s".into(),
            "-y".into(),
            "--json".into(),
            "--ifaces".into(),
            "wan1,wan2,wan3,wan4".into(),
        ])
        .unwrap();
        match out {
            ParseOutcome::Run(cfg) => {
                assert_eq!(cfg.preset, Preset::Cloudflare);
                assert_eq!(cfg.upload_method, UploadMethod::PostFixed);
                assert_eq!(cfg.threads, 16);
                assert_eq!(cfg.timeout_seconds, 8);
                assert_eq!(cfg.ip_family, IpFamily::V4);
                assert!(cfg.download_only);
                assert!(cfg.skip_single);
                assert!(cfg.non_interactive);
                assert!(cfg.json);
                assert_eq!(cfg.ifaces, vec!["wan1", "wan2", "wan3", "wan4"]);
            }
            other => panic!("expected Run, got {other:?}"),
        }
    }
}

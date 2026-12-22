use std::net::{IpAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use rustls::ClientConfig;
use serde::{Deserialize, Serialize};

use crate::net::{http_get_once, BindOptions, ParsedUrl};

#[derive(Clone, Debug, Default, Serialize)]
pub struct ClientMeta {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub city: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
}

#[derive(Deserialize)]
struct IpInfoResp {
    ip: Option<String>,
    org: Option<String>,
    city: Option<String>,
    country: Option<String>,
}

/// Best-effort lookup of client public IP / ASN via ipinfo.io (short 2.5s timeout).
pub fn fetch_client_metadata(
    enabled: bool,
    tls_cfg: &Arc<ClientConfig>,
    bind: &BindOptions,
) -> ClientMeta {
    if !enabled {
        return ClientMeta {
            status: "skipped".to_string(),
            ..Default::default()
        };
    }

    let Ok(url) = ParsedUrl::parse("https://ipinfo.io/json") else {
        return ClientMeta {
            status: "unavailable".to_string(),
            ..Default::default()
        };
    };

    let target_ip: Option<IpAddr> = ("ipinfo.io", 443)
        .to_socket_addrs()
        .ok()
        .and_then(|mut it| it.find(|a| a.is_ipv4()).or_else(|| it.next()))
        .map(|a| a.ip());

    let Some(ip) = target_ip else {
        return ClientMeta {
            status: "unavailable".to_string(),
            ..Default::default()
        };
    };

    match http_get_once(
        ip,
        &url,
        "Accept: application/json\r\n",
        tls_cfg,
        bind,
        Duration::from_millis(2500),
        16_384,
    ) {
        Ok((200, body, _)) => match serde_json::from_slice::<IpInfoResp>(&body) {
            Ok(info) => ClientMeta {
                status: "ok".to_string(),
                ip: info.ip,
                org: info.org,
                city: info.city,
                country: info.country,
            },
            Err(_) => ClientMeta {
                status: "unavailable".to_string(),
                ..Default::default()
            },
        },
        _ => ClientMeta {
            status: "unavailable".to_string(),
            ..Default::default()
        },
    }
}

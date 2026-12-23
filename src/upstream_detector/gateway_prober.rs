//! Gateway prober — HTTP probe to check if a gateway is a TollGate.
//!
//! Go `tollGateProber` (`src/upstream_session_manager/tollgate_prober.go`
//! at `0ebff6ff`) is two functions, and they are two here:
//! [`GatewayProber::probe`] is `ProbeGatewayWithContext`, and its
//! `perform_request` is `performRequestWithContext`.
//!
//! A probe that continues on anything but exactly a 200 takes a captive
//! portal's or a proxy's answer for a TollGate's, and that is the first call
//! a client-mode daemon makes.

use std::net::IpAddr;
use std::time::Duration;

use crate::config::schema::UpstreamDetectorConfig;
use crate::error::DetectorError;
use serde::Deserialize;

/// Go reads the answer through `io.LimitReader(resp.Body, 1<<20)`.
const BODY_LIMIT: usize = 1 << 20;

/// Go's defaults for the three probe settings (`config_manager_config.go`):
/// a 10 s request, three attempts 2 s apart.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_RETRY_COUNT: i32 = 3;
const DEFAULT_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Nostr kind of a TollGate's advertisement (Go `TollGateAdvertisementKind`).
const ADVERTISEMENT_KIND: u64 = 10021;

/// Go `User-Agent` and `Accept` of the probe (`performRequestWithContext`).
const USER_AGENT: &str = "TollGate-Upstream-Detector/1.0";
const ACCEPT: &str = "application/json";

#[derive(Debug, Deserialize)]
struct DiscoveryEvent {
    kind: u64,
    /// Absent in a terse event, and no error in Go, which fills it with "".
    #[serde(default)]
    #[allow(dead_code)]
    content: String,
    #[serde(default)]
    tags: Vec<Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct GatewayInfo {
    pub metric: String,
    pub step_size: u64,
    pub price_per_step: u64,
    pub mint_url: String,
}

pub struct GatewayProber {
    /// The client, or why it could not be built: a prober in that state
    /// answers every probe with that, and sends nothing. It is not given
    /// reqwest's default client in its place, which follows redirects and
    /// has no timeout.
    client: Result<reqwest::Client, String>,
    retry_count: i32,
    retry_delay: Duration,
}

impl GatewayProber {
    /// With Go's defaults, for a caller that has no configuration to hand.
    pub fn new() -> Self {
        Self::with_settings(DEFAULT_TIMEOUT, DEFAULT_RETRY_COUNT, DEFAULT_RETRY_DELAY)
    }

    /// From the upstream detector's configuration, as Go builds its prober
    /// from it. A duration the operator wrote that cannot be read falls back
    /// to Go's default for it, with a warning: the configuration keeps these
    /// as the strings it was given.
    pub fn with_config(config: &UpstreamDetectorConfig) -> Self {
        let (timeout, retry_count, retry_delay) = settings_of(config);
        Self::with_settings(timeout, retry_count, retry_delay)
    }

    fn with_settings(timeout: Duration, retry_count: i32, retry_delay: Duration) -> Self {
        Self::from_client(build_client(timeout, false), retry_count, retry_delay)
    }

    fn from_client(
        client: Result<reqwest::Client, String>,
        retry_count: i32,
        retry_delay: Duration,
    ) -> Self {
        GatewayProber {
            client,
            retry_count,
            retry_delay,
        }
    }

    /// Go `ProbeGatewayWithContext`. The address is checked before anything
    /// is sent to it, and the request is then made up to the configured
    /// number of times, the configured delay apart. What Go retries, this
    /// retries: a request that fails, and an answer that is not a 200. An
    /// answer that is a 200 and no advertisement is final, as its validation
    /// comes after the request in Go.
    pub async fn probe(&self, gateway_ip: &str) -> Result<GatewayInfo, DetectorError> {
        let url = gateway_url(&gateway_address(gateway_ip)?);
        self.probe_url(&url).await
    }

    /// One attempt, with the same address check and the same request: for a
    /// caller that schedules its own retries, as the upstream manager does.
    pub async fn probe_once(&self, gateway_ip: &str) -> Result<GatewayInfo, DetectorError> {
        self.once(&gateway_url(&gateway_address(gateway_ip)?)).await
    }

    /// The one attempt `probe_once` makes: the request, then the reading.
    async fn once(&self, url: &str) -> Result<GatewayInfo, DetectorError> {
        advertisement_in(&self.perform_request(url).await?)
    }

    async fn probe_url(&self, url: &str) -> Result<GatewayInfo, DetectorError> {
        let mut last = None;
        for attempt in 0..self.retry_count {
            if attempt > 0 {
                tracing::info!(
                    url,
                    attempt = attempt + 1,
                    total = self.retry_count,
                    "retrying tollgate probe (may not be a TollGate)"
                );
                tokio::time::sleep(self.retry_delay).await;
            }
            match self.perform_request(url).await {
                Ok(body) => return advertisement_in(&body),
                Err(error) => last = Some(error),
            }
        }
        Err(last.unwrap_or_else(|| DetectorError::ProbeRequest {
            url: url.to_string(),
            reason: format!(
                "no attempt was made: probe_retry_count is {}",
                self.retry_count
            ),
        }))
    }

    /// Go `performRequestWithContext`. An address is never named here that
    /// did not pass the check; the URL is taken as it is given, as Go takes
    /// it.
    async fn perform_request(&self, url: &str) -> Result<Vec<u8>, DetectorError> {
        let failed = |reason: String| DetectorError::ProbeRequest {
            url: url.to_string(),
            reason,
        };
        let client = self
            .client
            .as_ref()
            .map_err(|unbuilt| failed(unbuilt.clone()))?;
        let mut response = client
            .get(url)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .header(reqwest::header::ACCEPT, ACCEPT)
            .send()
            .await
            .map_err(|e| failed(format!("HTTP request failed: {e}")))?;

        // Exactly a 200, as Go. A 204, a 206 or a 302 is not a TollGate
        // answering.
        if response.status() != reqwest::StatusCode::OK {
            return Err(DetectorError::ProbeStatus {
                url: url.to_string(),
                status: response.status().to_string(),
            });
        }

        // A warning and nothing more, as in Go: an advertisement that
        // arrives as text/html is still taken for one. The media type is
        // compared, not the whole header, so `application/json;
        // charset=utf-8` is what it is.
        if let Some(content_type) = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
        {
            let media_type = content_type
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if media_type != "application/json" {
                tracing::warn!(
                    url,
                    content_type,
                    "gateway returned unexpected content type"
                );
            }
        }

        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| failed(format!("failed to read response body: {e}")))?
        {
            // Go reads such an answer cut at this length, and a cut event
            // fails to parse. It is refused here, and said so.
            if body.len() + chunk.len() > BODY_LIMIT {
                return Err(failed(format!(
                    "response too large: more than {BODY_LIMIT} bytes"
                )));
            }
            body.extend_from_slice(&chunk);
        }
        if body.is_empty() {
            return Err(failed("received empty response from gateway".to_string()));
        }
        Ok(body)
    }
}

impl Default for GatewayProber {
    fn default() -> Self {
        Self::new()
    }
}

/// The client Go builds (`NewTollGateProber`): its timeout on the whole
/// request, and no redirect followed ("for security"), so a portal's 302 is
/// the 302 it is. A timeout of zero is no timeout, as in Go's `http.Client`.
/// `no_proxy` keeps a test's request off any proxy the environment names;
/// Go's client, like the one here, honours one.
fn build_client(timeout: Duration, no_proxy: bool) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    if timeout > Duration::ZERO {
        builder = builder.timeout(timeout);
    }
    if no_proxy {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|e| format!("the probe's HTTP client could not be built: {e}"))
}

/// Go's three settings as the prober uses them.
fn settings_of(config: &UpstreamDetectorConfig) -> (Duration, i32, Duration) {
    let timeout = go_duration(&config.probe_timeout).unwrap_or_else(|| {
        tracing::warn!(
            value = %config.probe_timeout,
            "probe_timeout is not a duration Go can read; using 10s"
        );
        DEFAULT_TIMEOUT
    });
    let retry_delay = go_duration(&config.probe_retry_delay).unwrap_or_else(|| {
        tracing::warn!(
            value = %config.probe_retry_delay,
            "probe_retry_delay is not a duration Go can read; using 2s"
        );
        DEFAULT_RETRY_DELAY
    });
    (timeout, config.probe_retry_count, retry_delay)
}

/// Go `ProbeGatewayWithContext`'s check of the address, before any request
/// is made to it.
fn gateway_address(gateway_ip: &str) -> Result<IpAddr, DetectorError> {
    let refused = |reason: &str| DetectorError::InvalidGateway {
        gateway: gateway_ip.to_string(),
        reason: reason.to_string(),
    };
    if gateway_ip.is_empty() {
        return Err(refused("the gateway address is empty"));
    }
    let Ok(address) = gateway_ip.parse::<IpAddr>() else {
        return Err(refused("not an IP address"));
    };
    if leads_nowhere(address) {
        return Err(refused("a loopback, unspecified, or link-local address"));
    }
    Ok(address)
}

/// Go's `IsLoopback`, `IsUnspecified` and `IsLinkLocalUnicast` of a
/// `net.IP`: asked of its IPv4 form when it is an IPv4 address written as
/// an IPv6 one (`To4`).
fn leads_nowhere(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            address.is_loopback() || address.is_unspecified() || address.is_link_local()
        }
        IpAddr::V6(address) => match address.to_ipv4_mapped() {
            Some(mapped) => leads_nowhere(IpAddr::V4(mapped)),
            None => {
                // Go's `IsLinkLocalUnicast` of an IPv6 address is
                // `ip[0] == 0xfe && ip[1]&0xc0 == 0x80`: `fe80::/10`, RFC
                // 4291's link-local unicast. The first cut here compared
                // both bytes and let `fe90::` through `febf::` by, where Go
                // refuses them (run against Go 1.25.8 on 2026-12-23:
                // `fe90::1` and `febf::1` are link-local there).
                let link_local = address.segments()[0] & 0xffc0 == 0xfe80;
                address.is_loopback() || address.is_unspecified() || link_local
            }
        },
    }
}

/// Go `gatewayURL` with `bracketHost`: port 2121, no path, an IPv6 literal
/// bracketed.
fn gateway_url(address: &IpAddr) -> String {
    match address {
        IpAddr::V4(address) => format!("http://{address}:2121/"),
        IpAddr::V6(address) => format!("http://[{address}]:2121/"),
    }
}

/// Go `ParseAdvertisementFromBytes` and `ExtractAdvertisementInfo`, as far
/// as this port reads an advertisement: the kind, then the tags. The event's
/// signature (`ValidateAdvertisement`) is not checked yet.
fn advertisement_in(body: &[u8]) -> Result<GatewayInfo, DetectorError> {
    let event: DiscoveryEvent =
        serde_json::from_slice(body).map_err(|e| DetectorError::ProbeParse(e.to_string()))?;

    if event.kind != ADVERTISEMENT_KIND {
        return Err(DetectorError::NotTollGate { kind: event.kind });
    }

    let mut info = GatewayInfo {
        metric: "bytes".to_string(),
        step_size: 0,
        price_per_step: 0,
        mint_url: String::new(),
    };

    for tag in &event.tags {
        if tag.len() < 2 {
            continue;
        }
        match tag[0].as_str() {
            "metric" => info.metric = tag[1].clone(),
            "step_size" => {
                info.step_size = tag[1].parse().unwrap_or(0);
            }
            "price_per_step" if tag.len() >= 5 => {
                info.price_per_step = tag[2].parse().unwrap_or(0);
                info.mint_url = tag[4].clone();
            }
            _ => {}
        }
    }

    if info.mint_url.is_empty() {
        return Err(DetectorError::NoMintUrl);
    }

    Ok(info)
}

/// Go `time.ParseDuration`, as far as a configuration uses it: whole and
/// fractional numbers before `ns`, `us`, `ms`, `s`, `m` and `h`, one after
/// another ("10s", "5m0s", "1.5s"). A negative or an unreadable one is
/// `None`.
fn go_duration(text: &str) -> Option<Duration> {
    let text = text.trim();
    let text = text.strip_prefix('+').unwrap_or(text);
    if text.is_empty() {
        return None;
    }
    if text == "0" {
        return Some(Duration::ZERO);
    }

    let mut nanos: u128 = 0;
    let mut rest = text;
    while !rest.is_empty() {
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let (whole, after) = rest.split_at(digits);
        rest = after;
        let mut fraction = "";
        if let Some(after_dot) = rest.strip_prefix('.') {
            let fraction_digits = after_dot.len()
                - after_dot
                    .trim_start_matches(|c: char| c.is_ascii_digit())
                    .len();
            fraction = &after_dot[..fraction_digits];
            rest = &after_dot[fraction_digits..];
        }
        // ".5s" and "1.s" are durations to Go; ".s" is not.
        if whole.is_empty() && fraction.is_empty() {
            return None;
        }

        let unit_end = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let unit_nanos: u128 = match &rest[..unit_end] {
            "ns" => 1,
            "us" | "µs" | "μs" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60_000_000_000,
            "h" => 3_600_000_000_000,
            _ => return None,
        };
        rest = &rest[unit_end..];

        let whole: u128 = if whole.is_empty() {
            0
        } else {
            whole.parse().ok()?
        };
        nanos = nanos.checked_add(whole.checked_mul(unit_nanos)?)?;
        if !fraction.is_empty() {
            let scale = 10u128.checked_pow(fraction.len() as u32)?;
            let fraction: u128 = fraction.parse().ok()?;
            nanos = nanos.checked_add(fraction.checked_mul(unit_nanos)? / scale)?;
        }
    }
    u64::try_from(nanos).ok().map(Duration::from_nanos)
}

#[cfg(test)]
mod tests;

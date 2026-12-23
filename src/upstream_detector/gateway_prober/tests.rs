use super::*;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// A kind 10021 advertisement, as a TollGate serves one on port 2121.
const ADVERTISEMENT: &str = "{\"kind\":10021,\"content\":\"\",\
     \"tags\":[[\"metric\",\"bytes\"],[\"step_size\",\"1000\"],\
     [\"price_per_step\",\"cashu\",\"2\",\"sat\",\"https://mint.example/\"],\
     [\"name\",\"a gateway\"]]}";

/// What the gateway under test answers one connection with.
struct Answer {
    status: &'static str,
    content_type: &'static str,
    location: Option<String>,
    body: Vec<u8>,
}

impl Answer {
    /// A 200 carrying an advertisement.
    fn advertisement() -> Self {
        Answer {
            status: "200 OK",
            content_type: "application/json",
            location: None,
            body: ADVERTISEMENT.as_bytes().to_vec(),
        }
    }

    /// An advertisement carried by another status.
    fn advertisement_as(status: &'static str) -> Self {
        Answer {
            status,
            ..Self::advertisement()
        }
    }

    /// A 200 carrying `body`.
    fn ok(body: impl Into<Vec<u8>>) -> Self {
        Answer {
            status: "200 OK",
            content_type: "application/json",
            location: None,
            body: body.into(),
        }
    }

    fn with_status(status: &'static str) -> Self {
        Answer {
            status,
            content_type: "",
            location: None,
            body: Vec::new(),
        }
    }

    /// A redirect to `location`, with nothing to carry.
    fn redirect(status: &'static str, location: String) -> Self {
        Answer {
            status,
            content_type: "",
            location: Some(location),
            body: Vec::new(),
        }
    }
}

/// Answer each connection with the next of `answers`, keep the request
/// heads, and close. A connection that does not come within ten seconds
/// ends the gateway.
fn gateway(answers: Vec<Answer>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&heads);
    thread::spawn(move || {
        for answer in answers {
            let Some(mut stream) = accept_within(&listener) else {
                return;
            };
            let mut head = Vec::new();
            let mut buffer = [0u8; 2048];
            while !head.ends_with(b"\r\n\r\n") {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => head.extend_from_slice(&buffer[..read]),
                }
            }
            seen.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&head).into_owned());

            let mut response = format!("HTTP/1.1 {}\r\n", answer.status).into_bytes();
            if !answer.content_type.is_empty() {
                response.extend_from_slice(
                    format!("content-type: {}\r\n", answer.content_type).as_bytes(),
                );
            }
            if let Some(location) = &answer.location {
                response.extend_from_slice(format!("location: {location}\r\n").as_bytes());
            }
            response.extend_from_slice(
                format!(
                    "content-length: {}\r\nconnection: close\r\n\r\n",
                    answer.body.len()
                )
                .as_bytes(),
            );
            response.extend_from_slice(&answer.body);
            // A refused answer has the connection closed under this write.
            let _ = stream.write_all(&response);
        }
    });
    (url, heads)
}

fn accept_within(listener: &TcpListener) -> Option<TcpStream> {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                return Some(stream);
            }
            Err(ref error) if error.kind() == ErrorKind::WouldBlock => {
                if Instant::now() >= until {
                    return None;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
}

/// A prober that asks nothing of the environment: one attempt unless said
/// otherwise, and no proxy.
fn prober(retry_count: i32, retry_delay: Duration) -> GatewayProber {
    GatewayProber::from_client(
        build_client(Duration::from_secs(5), true),
        retry_count,
        retry_delay,
    )
}

fn requests_seen(heads: &Arc<Mutex<Vec<String>>>) -> usize {
    heads.lock().unwrap().len()
}

#[tokio::test]
async fn a_200_with_an_advertisement_is_a_tollgate() {
    let (url, heads) = gateway(vec![Answer::advertisement()]);

    let info = prober(1, Duration::ZERO)
        .probe_url(&url)
        .await
        .expect("the gateway is a TollGate");

    assert_eq!(info.metric, "bytes");
    assert_eq!(info.step_size, 1_000);
    assert_eq!(info.price_per_step, 2);
    assert_eq!(info.mint_url, "https://mint.example/");

    // Go's two headers of the probe (`performRequestWithContext`).
    let head = heads.lock().unwrap()[0].to_ascii_lowercase();
    assert!(head.starts_with("get / http/1.1\r\n"), "{head}");
    assert!(
        head.contains("\r\nuser-agent: tollgate-upstream-detector/1.0\r\n"),
        "{head}"
    );
    assert!(head.contains("\r\naccept: application/json\r\n"), "{head}");
}

#[tokio::test]
async fn only_exactly_a_200_continues() {
    // Each carries a TollGate's advertisement; none is a 200.
    for status in [
        "201 Created",
        "202 Accepted",
        "204 No Content",
        "206 Partial Content",
        "226 IM Used",
    ] {
        let (url, _) = gateway(vec![Answer::advertisement_as(status)]);
        let refusal = prober(1, Duration::ZERO)
            .probe_url(&url)
            .await
            .expect_err("anything but a 200 is not a TollGate answering");
        assert!(
            matches!(&refusal, DetectorError::ProbeStatus { status: ref seen, .. } if seen.starts_with(&status[..3])),
            "{status}: {refusal}"
        );
    }
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    // Where it points would answer a TollGate's advertisement, were it asked.
    let (elsewhere, elsewhere_heads) = gateway(vec![Answer::advertisement()]);
    let (url, heads) = gateway(vec![Answer::redirect(
        "302 Found",
        format!("{elsewhere}ad"),
    )]);

    let refusal = prober(1, Duration::ZERO)
        .probe_url(&url)
        .await
        .expect_err("a 302 is not a TollGate answering");

    assert!(
        matches!(&refusal, DetectorError::ProbeStatus { ref status, .. } if status.starts_with("302")),
        "{refusal}"
    );
    assert_eq!(requests_seen(&heads), 1, "the probe was sent once");
    assert_eq!(requests_seen(&elsewhere_heads), 0, "and nowhere else");
}

#[tokio::test]
async fn an_empty_answer_is_refused() {
    let (url, _) = gateway(vec![Answer::ok(Vec::<u8>::new())]);

    let refusal = prober(1, Duration::ZERO)
        .probe_url(&url)
        .await
        .expect_err("nothing came back");

    assert!(
        matches!(&refusal, DetectorError::ProbeRequest { ref reason, .. } if reason.contains("empty")),
        "{refusal}"
    );
}

#[tokio::test]
async fn a_prober_whose_client_cannot_be_built_fails_and_sends_nothing() {
    // It is not given reqwest's default client in its place: that one
    // follows redirects, and has no timeout.
    let (url, heads) = gateway(vec![Answer::advertisement()]);
    let prober = GatewayProber::from_client(
        Err("the TLS backend did not start".into()),
        3,
        Duration::ZERO,
    );

    let refusal = prober
        .probe_url(&url)
        .await
        .expect_err("no client, no probe");

    assert!(
        matches!(&refusal, DetectorError::ProbeRequest { ref reason, .. } if reason.contains("did not start")),
        "{refusal}"
    );
    assert_eq!(requests_seen(&heads), 0);
}

#[tokio::test]
async fn an_answer_over_one_mebibyte_is_refused() {
    let (url, _) = gateway(vec![Answer::ok(vec![b' '; BODY_LIMIT + 1])]);

    let refusal = prober(1, Duration::ZERO)
        .probe_url(&url)
        .await
        .expect_err("an answer past the limit is refused");

    assert!(
        matches!(&refusal, DetectorError::ProbeRequest { ref reason, .. } if reason.contains("too large")),
        "{refusal}"
    );
}

#[tokio::test]
async fn an_answer_that_is_no_advertisement_is_refused() {
    let (not_an_event, _) = gateway(vec![Answer::ok("<html>sign in</html>")]);
    let refusal = prober(1, Duration::ZERO)
        .probe_url(&not_an_event)
        .await
        .expect_err("not an event");
    assert!(matches!(refusal, DetectorError::ProbeParse(_)), "{refusal}");

    let (another_kind, _) = gateway(vec![Answer::ok(
        r#"{"kind":1,"content":"hello","tags":[]}"#,
    )]);
    let refusal = prober(1, Duration::ZERO)
        .probe_url(&another_kind)
        .await
        .expect_err("not an advertisement");
    assert!(
        matches!(refusal, DetectorError::NotTollGate { kind: 1 }),
        "{refusal}"
    );

    let (no_mint, _) = gateway(vec![Answer::ok(
        r#"{"kind":10021,"content":"","tags":[["metric","bytes"]]}"#,
    )]);
    let refusal = prober(1, Duration::ZERO)
        .probe_url(&no_mint)
        .await
        .expect_err("no mint named");
    assert!(matches!(refusal, DetectorError::NoMintUrl), "{refusal}");

    // With no content and no tags at all it is still read, and still names
    // no mint: Go fills both fields with nothing.
    let (bare, _) = gateway(vec![Answer::ok(r#"{"kind":10021}"#)]);
    let refusal = prober(1, Duration::ZERO)
        .probe_url(&bare)
        .await
        .expect_err("no mint named");
    assert!(matches!(refusal, DetectorError::NoMintUrl), "{refusal}");
}

#[tokio::test]
async fn an_advertisement_without_a_content_field_is_read() {
    // Go fills a field the event leaves out; so does this.
    let (url, _) = gateway(vec![Answer::ok(
        r#"{"kind":10021,"tags":[["metric","milliseconds"],["step_size","60000"],
            ["price_per_step","cashu","1","sat","https://mint.example/"]]}"#,
    )]);

    let info = prober(1, Duration::ZERO)
        .probe_url(&url)
        .await
        .expect("an advertisement");

    assert_eq!(info.metric, "milliseconds");
    assert_eq!(info.step_size, 60_000);
}

#[tokio::test]
async fn an_advertisement_that_arrives_as_something_else_is_still_taken_for_one() {
    // The content type is a warning in Go, and no more.
    let (url, _) = gateway(vec![Answer {
        status: "200 OK",
        content_type: "text/html; charset=utf-8",
        location: None,
        body: ADVERTISEMENT.as_bytes().to_vec(),
    }]);

    prober(1, Duration::ZERO)
        .probe_url(&url)
        .await
        .expect("the content type is a warning, as in Go");
}

#[tokio::test]
async fn a_failed_answer_is_retried_until_one_continues() {
    let (url, heads) = gateway(vec![
        Answer::with_status("503 Service Unavailable"),
        Answer::with_status("502 Bad Gateway"),
        Answer::advertisement(),
    ]);

    prober(3, Duration::ZERO)
        .probe_url(&url)
        .await
        .expect("the third answer is a TollGate's");

    assert_eq!(requests_seen(&heads), 3);
}

#[tokio::test]
async fn a_failed_answer_past_the_configured_count_is_the_answer() {
    let (url, heads) = gateway(vec![
        Answer::with_status("503 Service Unavailable"),
        Answer::with_status("503 Service Unavailable"),
        Answer::advertisement(),
    ]);

    let refusal = prober(2, Duration::ZERO)
        .probe_url(&url)
        .await
        .expect_err("two attempts were configured");

    assert!(
        matches!(&refusal, DetectorError::ProbeStatus { ref status, .. } if status.starts_with("503")),
        "{refusal}"
    );
    assert_eq!(
        requests_seen(&heads),
        2,
        "the third answer was never asked for"
    );
}

#[tokio::test]
async fn the_configured_delay_is_waited_between_attempts() {
    let (url, _) = gateway(vec![
        Answer::with_status("503 Service Unavailable"),
        Answer::advertisement(),
    ]);

    let started = Instant::now();
    prober(2, Duration::from_millis(200))
        .probe_url(&url)
        .await
        .expect("the second answer is a TollGate's");

    assert!(started.elapsed() >= Duration::from_millis(200));
}

#[tokio::test]
async fn one_attempt_is_all_that_probe_once_makes() {
    // The upstream manager retries on its next tick; a stall here is a stall
    // of the loop that moves funds.
    let (url, heads) = gateway(vec![
        Answer::with_status("503 Service Unavailable"),
        Answer::advertisement(),
    ]);

    let refusal = prober(3, Duration::ZERO)
        .once(&url)
        .await
        .expect_err("the first answer stands");

    assert!(
        matches!(&refusal, DetectorError::ProbeStatus { ref status, .. } if status.starts_with("503")),
        "{refusal}"
    );
    assert_eq!(
        requests_seen(&heads),
        1,
        "a second answer was never asked for"
    );
}

#[tokio::test]
async fn an_answer_that_is_no_advertisement_is_not_retried() {
    // A 200 is a successful request in Go; that it is no advertisement is
    // found afterwards, and is not retried.
    let (url, heads) = gateway(vec![
        Answer::ok(r#"{"kind":1,"content":"","tags":[]}"#),
        Answer::advertisement(),
    ]);

    let refusal = prober(3, Duration::ZERO)
        .probe_url(&url)
        .await
        .expect_err("a 200 that is no advertisement is final");

    assert!(
        matches!(refusal, DetectorError::NotTollGate { kind: 1 }),
        "{refusal}"
    );
    assert_eq!(requests_seen(&heads), 1);
}

#[tokio::test]
async fn a_count_of_zero_makes_no_request() {
    let (url, heads) = gateway(vec![Answer::advertisement()]);

    let refusal = prober(0, Duration::ZERO)
        .probe_url(&url)
        .await
        .expect_err("no attempt was configured");

    assert!(
        matches!(&refusal, DetectorError::ProbeRequest { ref reason, .. } if reason.contains("no attempt")),
        "{refusal}"
    );
    assert_eq!(requests_seen(&heads), 0);
}

#[test]
fn a_gateway_address_that_leads_nowhere_is_refused() {
    // Go's `TestProbeGateway_Rejects*`, and the forms they name.
    for gateway_ip in [
        "",
        " ",
        "gateway",
        "999.1.1.1",
        "192.168.1.1:2121",
        "127.0.0.1",
        "127.8.8.8",
        "::1",
        "::ffff:127.0.0.1",
        "0.0.0.0",
        "::",
        "::ffff:0.0.0.0",
        "169.254.1.1",
        "::ffff:169.254.1.1",
        "fe80::1",
        "fe80:ffff::1",
        // Go's link-local IPv6 is `fe80::/10`, not the `/16` its name
        // suggests: these are link-local to Go, and refused.
        "fe90::1",
        "febf::1",
        "febf:ffff::1",
    ] {
        assert!(
            matches!(
                gateway_address(gateway_ip),
                Err(DetectorError::InvalidGateway { .. })
            ),
            "{gateway_ip:?}"
        );
    }
}

#[test]
fn a_gateway_address_that_leads_somewhere_is_kept() {
    // Go's `TestProbeGateway_AcceptsPrivateIP`, and what else it lets by.
    for gateway_ip in [
        "192.168.1.1",
        "10.0.0.1",
        "172.16.0.1",
        "100.64.0.1",
        "::ffff:192.168.1.1",
        "2001:db8::1",
        // Site-local (deprecated): not link-local, so kept, as Go keeps it.
        "fec0::1",
        // The first address past `fe80::/10`.
        "fec0::",
    ] {
        assert!(gateway_address(gateway_ip).is_ok(), "{gateway_ip:?}");
    }
}

#[tokio::test]
async fn nothing_is_sent_to_an_address_that_leads_nowhere() {
    let prober = prober(3, Duration::ZERO);
    for gateway_ip in ["", "gateway", "127.0.0.1", "::1", "fe80::1"] {
        let refusal = prober
            .probe(gateway_ip)
            .await
            .expect_err("refused before any request");
        assert!(
            matches!(&refusal, DetectorError::InvalidGateway { ref gateway, .. } if gateway.as_str() == gateway_ip),
            "{gateway_ip:?}: {refusal}"
        );
        let refusal = prober
            .probe_once(gateway_ip)
            .await
            .expect_err("refused before any request");
        assert!(
            matches!(refusal, DetectorError::InvalidGateway { .. }),
            "{gateway_ip:?}: {refusal}"
        );
    }
}

#[test]
fn an_ipv6_gateway_is_bracketed_in_the_url() {
    let v4: IpAddr = "192.168.1.1".parse().unwrap();
    let v6: IpAddr = "2001:db8::1".parse().unwrap();

    assert_eq!(gateway_url(&v4), "http://192.168.1.1:2121/");
    assert_eq!(gateway_url(&v6), "http://[2001:db8::1]:2121/");
}

#[test]
fn a_duration_is_read_as_go_reads_one() {
    let seconds = |text: &str| go_duration(text).map(|duration| duration.as_secs());
    let millis = |text: &str| go_duration(text).map(|duration| duration.as_millis());

    assert_eq!(seconds("10s"), Some(10));
    assert_eq!(seconds("5m0s"), Some(300));
    assert_eq!(seconds("1h30m"), Some(5_400));
    assert_eq!(millis("250ms"), Some(250));
    assert_eq!(millis("1.5s"), Some(1_500));
    assert_eq!(millis("0.5h"), Some(1_800_000));
    assert_eq!(millis("1m30.5s"), Some(90_500));
    assert_eq!(millis("2us"), Some(0));
    assert_eq!(millis(".5s"), Some(500));
    assert_eq!(seconds("1.s"), Some(1));
    assert_eq!(seconds(" 10s "), Some(10));
    assert_eq!(seconds("+10s"), Some(10));
    assert_eq!(go_duration("0"), Some(Duration::ZERO));

    // Nothing Go would refuse is taken for a duration.
    for unreadable in ["", "10", "s", ".s", "-5s", "later", "1x", "1s 2", "1..5s"] {
        assert_eq!(go_duration(unreadable), None, "{unreadable:?}");
    }
}

#[test]
fn the_configuration_is_read_as_gos_prober_reads_it() {
    let config = UpstreamDetectorConfig {
        probe_timeout: "3s".into(),
        probe_retry_count: 5,
        probe_retry_delay: "250ms".into(),
        ..Default::default()
    };
    assert_eq!(
        settings_of(&config),
        (Duration::from_secs(3), 5, Duration::from_millis(250))
    );

    // A duration Go cannot read is not the operator's; Go's default is used.
    let config = UpstreamDetectorConfig {
        probe_timeout: "later".into(),
        probe_retry_delay: "soon".into(),
        ..Default::default()
    };
    assert_eq!(
        settings_of(&config),
        (Duration::from_secs(10), 3, Duration::from_secs(2))
    );

    // Zero is no timeout in Go's `http.Client`, not an immediate one.
    let config = UpstreamDetectorConfig {
        probe_timeout: "0".into(),
        probe_retry_delay: "0s".into(),
        ..Default::default()
    };
    assert_eq!(settings_of(&config), (Duration::ZERO, 3, Duration::ZERO));
}

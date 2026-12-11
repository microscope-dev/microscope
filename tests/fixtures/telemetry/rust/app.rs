// Rust telemetry fixture (pure stdlib, compiled directly with rustc):
// emits OTLP/HTTP JSON (logs, spans, metrics with counter reset), serves
// Prometheus /metrics, sends StatsD UDP packets, and logs JSON to stdout.

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::time::{SystemTime, UNIX_EPOCH};

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_owned())
}

fn post_otlp(host_port: &str, path: &str, body: &str) {
    let mut stream = TcpStream::connect(host_port).expect("connect OTLP HTTP");
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write OTLP");
    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    assert!(resp.starts_with("HTTP/1.1 200"), "OTLP {} failed: {}", path, resp);
}

fn main() {
    let otlp_endpoint = env_or("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318");
    let host_port = otlp_endpoint
        .trim_end_matches('/')
        .strip_prefix("http://")
        .unwrap_or("127.0.0.1:4318")
        .to_owned();
    let service = env_or("OTEL_SERVICE_NAME", "fixture-rust");
    let statsd_host = env_or("STATSD_HOST", "127.0.0.1");
    let statsd_port = env_or("STATSD_PORT", "8125");
    let prom_port = env_or("FIXTURE_PROM_PORT", "0");

    let trace_id = "55555555555555555555555555555555";
    let root_span = "5555555555555501";
    let child_span = "5555555555555502";

    let listener = TcpListener::bind(format!("127.0.0.1:{prom_port}")).expect("bind prom");
    let actual_port = listener.local_addr().unwrap().port();
    let _prom_thread = std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut s = stream;
            let mut buf = [0_u8; 1024];
            let _ = s.read(&mut buf);
            let body = "# TYPE fixture_prom_requests_total counter\nfixture_prom_requests_total{lang=\"rust\",code=\"200\"} 42\n# TYPE fixture_prom_temp gauge\nfixture_prom_temp{lang=\"rust\"} 21.5\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(resp.as_bytes());
        }
    });

    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64;
    let res = format!(
        r#"{{"attributes":[{{"key":"service.name","value":{{"stringValue":"{service}"}}}},{{"key":"deployment.environment.name","value":{{"stringValue":"test"}}}},{{"key":"fixture.lang","value":{{"stringValue":"rust"}}}}]}}"#
    );

    let traces = format!(
        r#"{{"resourceSpans":[{{"resource":{res},"scopeSpans":[{{"scope":{{"name":"fixture.rust"}},"spans":[{{"traceId":"{trace_id}","spanId":"{root_span}","name":"POST /orders","kind":"SPAN_KIND_SERVER","startTimeUnixNano":"{}","endTimeUnixNano":"{now_ns}","status":{{"code":"STATUS_CODE_OK"}},"attributes":[{{"key":"http.status_code","value":{{"intValue":"200"}}}}]}},{{"traceId":"{trace_id}","spanId":"{child_span}","parentSpanId":"{root_span}","name":"SELECT orders","kind":"SPAN_KIND_CLIENT","startTimeUnixNano":"{}","endTimeUnixNano":"{}","status":{{"code":"STATUS_CODE_ERROR","message":"timeout"}},"attributes":[{{"key":"server.address","value":{{"stringValue":"pg-primary"}}}},{{"key":"db.statement","value":{{"stringValue":"SELECT * FROM users WHERE email = 'eve@example.com'"}}}}]}}]}}]}}]}}"#,
        now_ns - 600_000_000,
        now_ns - 550_000_000,
        now_ns - 20_000_000
    );
    post_otlp(&host_port, "/v1/traces", &traces);

    let logs = format!(
        r#"{{"resourceLogs":[{{"resource":{res},"scopeLogs":[{{"scope":{{"name":"fixture.rust"}},"logRecords":[{{"timeUnixNano":"{now_ns}","observedTimeUnixNano":"{now_ns}","severityNumber":17,"severityText":"ERROR","traceId":"{trace_id}","spanId":"{child_span}","body":{{"stringValue":"connection refused while charging order"}},"attributes":[{{"key":"user.id","value":{{"stringValue":"8812"}}}}]}}]}}]}}]}}"#
    );
    post_otlp(&host_port, "/v1/logs", &logs);

    let start1 = now_ns - 10_000_000_000;
    let start2 = now_ns - 1_000_000_000;
    for (ts, start_ts, val) in [
        (now_ns - 3_000_000_000, start1, 10.0),
        (now_ns - 2_000_000_000, start1, 25.0),
        (now_ns - 500_000_000, start2, 7.0),
    ] {
        let metrics = format!(
            r#"{{"resourceMetrics":[{{"resource":{res},"scopeMetrics":[{{"metrics":[{{"name":"fixture_requests_total","unit":"1","sum":{{"aggregationTemporality":"AGGREGATION_TEMPORALITY_CUMULATIVE","isMonotonic":true,"dataPoints":[{{"startTimeUnixNano":"{start_ts}","timeUnixNano":"{ts}","asDouble":{val},"attributes":[{{"key":"code","value":{{"stringValue":"200"}}}}]}}]}}}},{{"name":"fixture_queue_depth","unit":"1","gauge":{{"dataPoints":[{{"timeUnixNano":"{ts}","asDouble":12.0}}]}}}},{{"name":"fixture_latency_seconds","unit":"s","histogram":{{"aggregationTemporality":"AGGREGATION_TEMPORALITY_DELTA","dataPoints":[{{"timeUnixNano":"{ts}","count":"4","sum":1.2,"explicitBounds":[0.1,0.5,1.0],"bucketCounts":["1","2","1","0"]}}]}}}}]}}]}}]}}"#
        );
        post_otlp(&host_port, "/v1/metrics", &metrics);
    }

    let udp = UdpSocket::bind("127.0.0.1:0").expect("bind udp");
    let pkt = format!("fixture.statsd.hits:5|c|#service:{service},lang:rust\nfixture.statsd.mem:64|g|#service:{service}\n");
    let _ = udp.send_to(pkt.as_bytes(), format!("{statsd_host}:{statsd_port}"));

    println!(
        r#"{{"level":"info","msg":"rust fixture ready","prom_port":{actual_port},"trace_id":"{trace_id}"}}"#
    );
    if env_or("FIXTURE_WAIT_STDIN", "1") == "1" {
        let mut sink = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut sink);
    }
}

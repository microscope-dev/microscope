use super::*;

#[test]
fn json_log_timestamps_parse_numeric_s_ms_us_ns_and_rfc3339() {
    let fallback = 1_600_000_000_000_000_000_i64;
    let sender = RawSenderContext::default();
    let cases: &[(&str, i64)] = &[
        (
            r#"{"ts":1700000000,"msg":"int-s"}"#,
            1_700_000_000_000_000_000,
        ),
        (
            r#"{"ts":1700000000.25,"msg":"zap-float-s"}"#,
            1_700_000_000_250_000_000,
        ),
        (
            r#"{"time":1700000000123,"msg":"pino-ms"}"#,
            1_700_000_000_123_000_000,
        ),
        (
            r#"{"time":1700000000123.5,"msg":"float-ms"}"#,
            1_700_000_000_123_500_000,
        ),
        (
            r#"{"ts":1700000000123456,"msg":"int-us"}"#,
            1_700_000_000_123_456_000,
        ),
        (
            r#"{"ts":1700000000123456.25,"msg":"float-us"}"#,
            1_700_000_000_123_456_250,
        ),
        (
            r#"{"timestamp":1700000000123456789,"msg":"int-ns"}"#,
            1_700_000_000_123_456_789,
        ),
        (
            r#"{"time":"2023-11-14T22:13:20.123Z","msg":"bunyan-rfc3339"}"#,
            1_700_000_000_123_000_000,
        ),
        (
            r#"{"time":"2023-11-14T17:13:20.123-05:00","msg":"rfc3339-offset"}"#,
            1_700_000_000_123_000_000,
        ),
        (r#"{"time":42,"msg":"duration-ignored"}"#, fallback),
        (r#"{"time":0,"msg":"zero-ignored"}"#, fallback),
        (r#"{"time":-5,"msg":"neg-ignored"}"#, fallback),
        (r#"{"time":"not-a-date","msg":"bad-str"}"#, fallback),
    ];
    for &(line, expected_ts) in cases {
        let log = line_to_raw_log(fallback, "stdout", line.to_owned(), &sender);
        assert_eq!(log.ts_ns, expected_ts, "line: {line}");
    }
    assert_eq!(
        parse_json_timestamp_ns(&serde_json::json!(1.7e18)),
        Some(1_700_000_000_000_000_000)
    );
    assert_eq!(parse_json_timestamp_ns(&serde_json::Value::Null), None);
    assert_eq!(parse_json_timestamp_ns(&serde_json::json!(true)), None);
}

#[test]
fn json_log_levels_map_pino_numeric_levels_10_to_60() {
    let ts = 1_700_000_000_000_000_000_i64;
    let sender = RawSenderContext::default();
    let cases: &[(&str, u8, &str)] = &[
        (r#"{"level":10,"msg":"trace"}"#, 1, "TRACE"),
        (r#"{"level":20,"msg":"debug"}"#, 5, "DEBUG"),
        (r#"{"level":30,"msg":"info"}"#, 9, "INFO"),
        (r#"{"level":40,"msg":"warn"}"#, 13, "WARN"),
        (r#"{"level":50,"msg":"error"}"#, 17, "ERROR"),
        (r#"{"level":60,"msg":"fatal"}"#, 21, "FATAL"),
        (r#"{"level":55,"msg":"custom-err"}"#, 17, "ERROR"),
        (r#"{"level":"error","msg":"text-err"}"#, 17, "ERROR"),
        // Out-of-range numeric levels leave stream default intact (stdout -> INFO).
        (r#"{"level":0,"msg":"zero"}"#, 9, "INFO"),
    ];
    for &(line, expected_sev, expected_txt) in cases {
        let log = line_to_raw_log(ts, "stdout", line.to_owned(), &sender);
        assert_eq!(log.severity, expected_sev, "line: {line}");
        assert_eq!(log.severity_text, expected_txt, "line: {line}");
    }
}

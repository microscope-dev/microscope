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

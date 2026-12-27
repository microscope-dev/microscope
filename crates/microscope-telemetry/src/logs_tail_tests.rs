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
        // Out-of-range numeric levels leave severity unspecified (0 / "").
        (r#"{"level":0,"msg":"zero"}"#, 0, ""),
        (r#"{"message":"pyjson","levelname":"WARNING"}"#, 13, "WARN"),
        (
            r#"{"text":"x","record":{"level":{"name":"ERROR","no":40},"message":"loguru"}}"#,
            17,
            "ERROR",
        ),
    ];
    for &(line, expected_sev, expected_txt) in cases {
        let log = line_to_raw_log(ts, "stdout", line.to_owned(), &sender);
        assert_eq!(log.severity, expected_sev, "line: {line}");
        assert_eq!(log.severity_text, expected_txt, "line: {line}");
    }
}

#[test]
fn plain_text_levels_and_unleveled_stderr_never_default_to_error() {
    let ts = 1_700_000_000_000_000_000_i64;
    let sender = RawSenderContext::default();
    let cases: &[(&str, &str, u8, &str)] = &[
        ("stderr", "DEBUG:shop:a debug message", 5, "DEBUG"),
        ("stderr", "INFO:shop:a info message", 9, "INFO"),
        ("stderr", "WARNING:shop:a warning message", 13, "WARN"),
        ("stderr", "ERROR:shop:a error message", 17, "ERROR"),
        ("stderr", "CRITICAL:shop:a critical message", 21, "FATAL"),
        ("stderr", "[INFO] started", 9, "INFO"),
        (
            "stderr",
            "[2026-12-27 10:00:00 +0000] [1234] [INFO] Starting gunicorn",
            9,
            "INFO",
        ),
        (
            "stderr",
            "2026-12-27 10:00:00,123 - shop - WARNING - slow",
            13,
            "WARN",
        ),
        (
            "stderr",
            "2026-12-27 10:00:00.123 | ERROR    | app:main:5 - boom",
            17,
            "ERROR",
        ),
        ("stderr", "2026-12-27T10:00:00Z  WARN retrying", 13, "WARN"),
        ("stderr", "time=2026-12-27 level=debug msg=ok", 5, "DEBUG"),
        (
            "stderr",
            "\x1b[32mINFO\x1b[0m:     127.0.0.1 GET /",
            9,
            "INFO",
        ),
        ("stderr", "plain message with no level", 0, ""),
        ("stdout", "plain stdout message", 0, ""),
        ("stderr", "an error word in prose without delimiter", 0, ""),
        ("stderr", "KeyError: 'missing'", 0, ""),
    ];
    for &(stream, line, expected_sev, expected_txt) in cases {
        let log = line_to_raw_log(ts, stream, line.to_owned(), &sender);
        assert_eq!(log.severity, expected_sev, "stream={stream} line={line}");
        assert_eq!(
            log.severity_text, expected_txt,
            "stream={stream} line={line}"
        );
    }
}

#[test]
fn multiline_joiner_joins_python_tracebacks_and_keeps_unrelated_info_separate() {
    let mut ml = MultilineJoiner::default();
    assert!(ml.push(1, "stderr", "INFO:shop:starting", 1).is_none());
    // Standalone traceback after INFO flushes INFO first instead of attaching to INFO.
    let flushed_info = ml
        .push(2, "stderr", "Traceback (most recent call last):", 2)
        .unwrap();
    assert_eq!(flushed_info.2, "INFO:shop:starting");
    assert!(
        ml.push(3, "stderr", "  File \"app.py\", line 1, in <module>", 3)
            .is_none()
    );
    assert!(ml.push(4, "stderr", "    1 / 0", 4).is_none());
    assert!(
        ml.push(5, "stderr", "ZeroDivisionError: division by zero", 5)
            .is_none()
    );
    // Next line flushes the standalone traceback.
    let flushed_tb = ml.push(6, "stderr", "ERROR:shop:lookup failed", 6).unwrap();
    assert!(
        flushed_tb
            .2
            .starts_with("Traceback (most recent call last):")
    );
    assert!(
        flushed_tb
            .2
            .ends_with("ZeroDivisionError: division by zero")
    );
    // Traceback after ERROR attaches to the ERROR header as one record.
    assert!(
        ml.push(7, "stderr", "Traceback (most recent call last):", 7)
            .is_none()
    );
    assert!(
        ml.push(
            8,
            "stderr",
            "  File \"log_levels.py\", line 9, in <module>",
            8
        )
        .is_none()
    );
    assert!(
        ml.push(9, "stderr", "    try: {}[\"missing\"]", 9)
            .is_none()
    );
    assert!(
        ml.push(10, "stderr", "         ~~^^^^^^^^^^^", 10)
            .is_none()
    );
    assert!(ml.push(11, "stderr", "KeyError: 'missing'", 11).is_none());
    let flushed_err = ml.flush_idle(12, true).unwrap();
    assert!(
        flushed_err
            .2
            .starts_with("ERROR:shop:lookup failed\nTraceback")
    );
    assert!(flushed_err.2.ends_with("KeyError: 'missing'"));
}

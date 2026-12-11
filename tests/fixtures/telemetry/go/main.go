package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"strconv"
	"strings"
	"time"
)

func envOr(k, def string) string {
	if v := os.Getenv(k); v != "" {
		return v
	}
	return def
}

func postOtlp(base, path string, payload any) {
	b, err := json.Marshal(payload)
	if err != nil {
		panic(err)
	}
	resp, err := http.Post(base+path, "application/json", bytes.NewReader(b))
	if err != nil {
		panic(err)
	}
	defer resp.Body.Close()
	if resp.StatusCode >= 300 {
		panic(fmt.Sprintf("OTLP %s returned %d", path, resp.StatusCode))
	}
}

func main() {
	otlpBase := strings.TrimRight(envOr("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318"), "/")
	service := envOr("OTEL_SERVICE_NAME", "fixture-go")
	statsdHost := envOr("STATSD_HOST", "127.0.0.1")
	statsdPort := envOr("STATSD_PORT", "8125")
	promPort := envOr("FIXTURE_PROM_PORT", "0")

	const traceID = "33333333333333333333333333333333"
	const rootSpan = "3333333333333301"
	const childSpan = "3333333333333302"

	ln, err := net.Listen("tcp", "127.0.0.1:"+promPort)
	if err != nil {
		panic(err)
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/metrics", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/plain; version=0.0.4")
		fmt.Fprint(w, "# TYPE fixture_prom_requests_total counter\nfixture_prom_requests_total{lang=\"go\",code=\"200\"} 42\n# TYPE fixture_prom_temp gauge\nfixture_prom_temp{lang=\"go\"} 21.5\n")
	})
	srv := &http.Server{Handler: mux}
	go srv.Serve(ln)
	defer srv.Close()

	nowNs := time.Now().UnixNano()
	res := map[string]any{
		"attributes": []map[string]any{
			{"key": "service.name", "value": map[string]any{"stringValue": service}},
			{"key": "deployment.environment.name", "value": map[string]any{"stringValue": "test"}},
			{"key": "fixture.lang", "value": map[string]any{"stringValue": "go"}},
		},
	}

	postOtlp(otlpBase, "/v1/traces", map[string]any{
		"resourceSpans": []map[string]any{{
			"resource": res,
			"scopeSpans": []map[string]any{{
				"scope": map[string]any{"name": "fixture.go"},
				"spans": []map[string]any{
					{
						"traceId":           traceID,
						"spanId":            rootSpan,
						"name":              "POST /orders",
						"kind":              "SPAN_KIND_SERVER",
						"startTimeUnixNano": strconv.FormatInt(nowNs-600_000_000, 10),
						"endTimeUnixNano":   strconv.FormatInt(nowNs, 10),
						"status":            map[string]any{"code": "STATUS_CODE_OK"},
						"attributes":        []map[string]any{{"key": "http.status_code", "value": map[string]any{"intValue": "200"}}},
					},
					{
						"traceId":           traceID,
						"spanId":            childSpan,
						"parentSpanId":      rootSpan,
						"name":              "SELECT orders",
						"kind":              "SPAN_KIND_CLIENT",
						"startTimeUnixNano": strconv.FormatInt(nowNs-550_000_000, 10),
						"endTimeUnixNano":   strconv.FormatInt(nowNs-20_000_000, 10),
						"status":            map[string]any{"code": "STATUS_CODE_ERROR", "message": "timeout"},
						"attributes": []map[string]any{
							{"key": "server.address", "value": map[string]any{"stringValue": "pg-primary"}},
							{"key": "db.statement", "value": map[string]any{"stringValue": "SELECT * FROM users WHERE email = 'carol@example.com'"}},
						},
					},
				},
			}},
		}},
	})

	postOtlp(otlpBase, "/v1/logs", map[string]any{
		"resourceLogs": []map[string]any{{
			"resource": res,
			"scopeLogs": []map[string]any{{
				"scope": map[string]any{"name": "fixture.go"},
				"logRecords": []map[string]any{{
					"timeUnixNano":         strconv.FormatInt(nowNs, 10),
					"observedTimeUnixNano": strconv.FormatInt(nowNs, 10),
					"severityNumber":       17,
					"severityText":         "ERROR",
					"traceId":              traceID,
					"spanId":               childSpan,
					"body":                 map[string]any{"stringValue": "connection refused while charging order"},
					"attributes":           []map[string]any{{"key": "user.id", "value": map[string]any{"stringValue": "8812"}}},
				}},
			}},
		}},
	})

	start1 := nowNs - 10_000_000_000
	start2 := nowNs - 1_000_000_000
	points := [][3]int64{
		{nowNs - 3_000_000_000, start1, 10},
		{nowNs - 2_000_000_000, start1, 25},
		{nowNs - 500_000_000, start2, 7},
	}
	for _, pt := range points {
		postOtlp(otlpBase, "/v1/metrics", map[string]any{
			"resourceMetrics": []map[string]any{{
				"resource": res,
				"scopeMetrics": []map[string]any{{
					"metrics": []map[string]any{
						{
							"name": "fixture_requests_total",
							"unit": "1",
							"sum": map[string]any{
								"aggregationTemporality": "AGGREGATION_TEMPORALITY_CUMULATIVE",
								"isMonotonic":            true,
								"dataPoints": []map[string]any{{
									"startTimeUnixNano": strconv.FormatInt(pt[1], 10),
									"timeUnixNano":      strconv.FormatInt(pt[0], 10),
									"asDouble":          float64(pt[2]),
									"attributes":        []map[string]any{{"key": "code", "value": map[string]any{"stringValue": "200"}}},
								}},
							},
						},
						{
							"name": "fixture_queue_depth",
							"unit": "1",
							"gauge": map[string]any{
								"dataPoints": []map[string]any{{
									"timeUnixNano": strconv.FormatInt(pt[0], 10),
									"asDouble":     12.0,
								}},
							},
						},
						{
							"name": "fixture_latency_seconds",
							"unit": "s",
							"histogram": map[string]any{
								"aggregationTemporality": "AGGREGATION_TEMPORALITY_DELTA",
								"dataPoints": []map[string]any{{
									"timeUnixNano":   strconv.FormatInt(pt[0], 10),
									"count":          "4",
									"sum":            1.2,
									"explicitBounds": []float64{0.1, 0.5, 1.0},
									"bucketCounts":   []string{"1", "2", "1", "0"},
								}},
							},
						},
					},
				}},
			}},
		})
	}

	conn, err := net.Dial("udp", net.JoinHostPort(statsdHost, statsdPort))
	if err == nil {
		fmt.Fprintf(conn, "fixture.statsd.hits:5|c|#service:%s,lang:go\nfixture.statsd.mem:64|g|#service:%s\n", service, service)
		conn.Close()
	}

	actualPort := ln.Addr().(*net.TCPAddr).Port
	fmt.Printf("{\"level\":\"info\",\"msg\":\"go fixture ready\",\"prom_port\":%d,\"trace_id\":\"%s\"}\n", actualPort, traceID)
	if envOr("FIXTURE_WAIT_STDIN", "1") == "1" {
		_, _ = io.ReadAll(os.Stdin)
	}
}

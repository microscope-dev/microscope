import com.sun.net.httpserver.HttpServer;
import java.io.OutputStream;
import java.net.DatagramPacket;
import java.net.DatagramSocket;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;

public class App {
    private static String envOr(String key, String def) {
        String v = System.getenv(key);
        return (v != null && !v.isEmpty()) ? v : def;
    }

    private static void postOtlp(HttpClient client, String base, String path, String json) throws Exception {
        HttpRequest req = HttpRequest.newBuilder()
            .uri(URI.create(base + path))
            .header("Content-Type", "application/json")
            .POST(HttpRequest.BodyPublishers.ofString(json, StandardCharsets.UTF_8))
            .build();
        HttpResponse<String> resp = client.send(req, HttpResponse.BodyHandlers.ofString());
        if (resp.statusCode() >= 300) {
            throw new RuntimeException("OTLP " + path + " failed: " + resp.statusCode());
        }
    }

    public static void main(String[] args) throws Exception {
        String otlpBase = envOr("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318").replaceAll("/+$", "");
        String service = envOr("OTEL_SERVICE_NAME", "fixture-java");
        String statsdHost = envOr("STATSD_HOST", "127.0.0.1");
        int statsdPort = Integer.parseInt(envOr("STATSD_PORT", "8125"));
        int promPort = Integer.parseInt(envOr("FIXTURE_PROM_PORT", "0"));

        String traceId = "44444444444444444444444444444444";
        String rootSpan = "4444444444444401";
        String childSpan = "4444444444444402";

        HttpServer srv = HttpServer.create(new InetSocketAddress("127.0.0.1", promPort), 0);
        srv.createContext("/metrics", ex -> {
            byte[] body = ("# TYPE fixture_prom_requests_total counter\n"
                + "fixture_prom_requests_total{lang=\"java\",code=\"200\"} 42\n"
                + "# TYPE fixture_prom_temp gauge\n"
                + "fixture_prom_temp{lang=\"java\"} 21.5\n").getBytes(StandardCharsets.UTF_8);
            ex.getResponseHeaders().add("Content-Type", "text/plain; version=0.0.4");
            ex.sendResponseHeaders(200, body.length);
            try (OutputStream os = ex.getResponseBody()) {
                os.write(body);
            }
        });
        srv.start();
        int actualPort = srv.getAddress().getPort();

        HttpClient client = HttpClient.newHttpClient();
        long nowNs = System.currentTimeMillis() * 1_000_000L;
        String res = "{\"attributes\":["
            + "{\"key\":\"service.name\",\"value\":{\"stringValue\":\"" + service + "\"}},"
            + "{\"key\":\"deployment.environment.name\",\"value\":{\"stringValue\":\"test\"}},"
            + "{\"key\":\"fixture.lang\",\"value\":{\"stringValue\":\"java\"}}"
            + "]}";

        String traces = "{\"resourceSpans\":[{\"resource\":" + res + ",\"scopeSpans\":[{\"scope\":{\"name\":\"fixture.java\"},\"spans\":["
            + "{\"traceId\":\"" + traceId + "\",\"spanId\":\"" + rootSpan + "\",\"name\":\"POST /orders\",\"kind\":\"SPAN_KIND_SERVER\","
            + "\"startTimeUnixNano\":\"" + (nowNs - 600_000_000L) + "\",\"endTimeUnixNano\":\"" + nowNs + "\","
            + "\"status\":{\"code\":\"STATUS_CODE_OK\"},\"attributes\":[{\"key\":\"http.status_code\",\"value\":{\"intValue\":\"200\"}}]},"
            + "{\"traceId\":\"" + traceId + "\",\"spanId\":\"" + childSpan + "\",\"parentSpanId\":\"" + rootSpan + "\",\"name\":\"SELECT orders\",\"kind\":\"SPAN_KIND_CLIENT\","
            + "\"startTimeUnixNano\":\"" + (nowNs - 550_000_000L) + "\",\"endTimeUnixNano\":\"" + (nowNs - 20_000_000L) + "\","
            + "\"status\":{\"code\":\"STATUS_CODE_ERROR\",\"message\":\"timeout\"},\"attributes\":["
            + "{\"key\":\"server.address\",\"value\":{\"stringValue\":\"pg-primary\"}},"
            + "{\"key\":\"db.statement\",\"value\":{\"stringValue\":\"SELECT * FROM users WHERE email = 'dave@example.com'\"}}]}"
            + "]}]}]}";
        postOtlp(client, otlpBase, "/v1/traces", traces);

        String logs = "{\"resourceLogs\":[{\"resource\":" + res + ",\"scopeLogs\":[{\"scope\":{\"name\":\"fixture.java\"},\"logRecords\":[{"
            + "\"timeUnixNano\":\"" + nowNs + "\",\"observedTimeUnixNano\":\"" + nowNs + "\",\"severityNumber\":17,\"severityText\":\"ERROR\","
            + "\"traceId\":\"" + traceId + "\",\"spanId\":\"" + childSpan + "\","
            + "\"body\":{\"stringValue\":\"connection refused while charging order\"},"
            + "\"attributes\":[{\"key\":\"user.id\",\"value\":{\"stringValue\":\"8812\"}}]}]}]}]}";
        postOtlp(client, otlpBase, "/v1/logs", logs);

        long start1 = nowNs - 10_000_000_000L;
        long start2 = nowNs - 1_000_000_000L;
        long[][] pts = {
            {nowNs - 3_000_000_000L, start1, 10L},
            {nowNs - 2_000_000_000L, start1, 25L},
            {nowNs - 500_000_000L, start2, 7L}
        };
        for (long[] pt : pts) {
            String metrics = "{\"resourceMetrics\":[{\"resource\":" + res + ",\"scopeMetrics\":[{\"metrics\":["
                + "{\"name\":\"fixture_requests_total\",\"unit\":\"1\",\"sum\":{\"aggregationTemporality\":\"AGGREGATION_TEMPORALITY_CUMULATIVE\",\"isMonotonic\":true,"
                + "\"dataPoints\":[{\"startTimeUnixNano\":\"" + pt[1] + "\",\"timeUnixNano\":\"" + pt[0] + "\",\"asDouble\":" + pt[2] + ".0,\"attributes\":[{\"key\":\"code\",\"value\":{\"stringValue\":\"200\"}}]}]}},"
                + "{\"name\":\"fixture_queue_depth\",\"unit\":\"1\",\"gauge\":{\"dataPoints\":[{\"timeUnixNano\":\"" + pt[0] + "\",\"asDouble\":12.0}]}},"
                + "{\"name\":\"fixture_latency_seconds\",\"unit\":\"s\",\"histogram\":{\"aggregationTemporality\":\"AGGREGATION_TEMPORALITY_DELTA\","
                + "\"dataPoints\":[{\"timeUnixNano\":\"" + pt[0] + "\",\"count\":\"4\",\"sum\":1.2,\"explicitBounds\":[0.1,0.5,1.0],\"bucketCounts\":[\"1\",\"2\",\"1\",\"0\"]}]}}"
                + "]}]}]}";
            postOtlp(client, otlpBase, "/v1/metrics", metrics);
        }

        byte[] pkt = ("fixture.statsd.hits:5|c|#service:" + service + ",lang:java\nfixture.statsd.mem:64|g|#service:" + service + "\n")
            .getBytes(StandardCharsets.UTF_8);
        try (DatagramSocket ds = new DatagramSocket()) {
            ds.send(new DatagramPacket(pkt, pkt.length, InetAddress.getByName(statsdHost), statsdPort));
        }

        System.out.println("{\"level\":\"info\",\"msg\":\"java fixture ready\",\"prom_port\":" + actualPort + ",\"trace_id\":\"" + traceId + "\"}");
        System.out.flush();
        if (!"0".equals(envOr("FIXTURE_WAIT_STDIN", "1"))) {
            while (System.in.read() != -1) {}
        }
        srv.stop(0);
    }
}

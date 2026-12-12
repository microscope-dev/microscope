import io.opentelemetry.api.logs.Severity;
import io.opentelemetry.api.trace.StatusCode;
import io.opentelemetry.sdk.autoconfigure.AutoConfiguredOpenTelemetrySdk;
import io.opentelemetry.sdk.metrics.Aggregation;
import io.opentelemetry.sdk.metrics.InstrumentSelector;
import io.opentelemetry.sdk.metrics.View;

class App {
    public static void main(String[] args) {
        try (var sdk = AutoConfiguredOpenTelemetrySdk.builder()
                .addMeterProviderCustomizer((builder, config) -> builder.registerView(
                        InstrumentSelector.builder().setName("queueSize").build(),
                        View.builder().setAggregation(Aggregation.drop()).build()))
                .disableShutdownHook().build().getOpenTelemetrySdk()) {
            var span = sdk.getTracer("fixture").spanBuilder("checkout").startSpan();
            try (var scope = span.makeCurrent()) {
                sdk.getLogsBridge().get("fixture").logRecordBuilder()
                        .setSeverity(Severity.ERROR).setSeverityText("ERROR")
                        .setBody("checkout failed").emit();
                span.setStatus(StatusCode.ERROR);
            } finally {
                span.end();
            }

            var meter = sdk.getMeter("fixture");
            meter.counterBuilder("sdk_requests").build().add(Long.parseLong(System.getenv("SDK_COUNT")));
            meter.gaugeBuilder("sdk_depth").build().set(3);
            var latency = meter.histogramBuilder("sdk_latency").build();
            latency.record(12);
            latency.record(42);
        }
    }
}

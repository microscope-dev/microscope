use opentelemetry::{
    logs::{LogRecord, Logger, LoggerProvider, Severity},
    metrics::MeterProvider,
    trace::{Status, TraceContextExt, Tracer, TracerProvider},
};
use opentelemetry_otlp::{LogExporter, MetricExporter, SpanExporter};
use opentelemetry_sdk::{
    logs::SdkLoggerProvider, metrics::SdkMeterProvider, trace::SdkTracerProvider,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let count = std::env::var("SDK_COUNT")?.parse()?;
    let traces = SdkTracerProvider::builder()
        .with_batch_exporter(SpanExporter::builder().with_http().build()?)
        .build();
    let logs = SdkLoggerProvider::builder()
        .with_batch_exporter(LogExporter::builder().with_http().build()?)
        .build();
    let metrics = SdkMeterProvider::builder()
        .with_periodic_exporter(MetricExporter::builder().with_http().build()?)
        .build();

    traces.tracer("fixture").in_span("checkout", |cx| {
        cx.span().set_status(Status::error("checkout failed"));
        let logger = logs.logger("fixture");
        let mut record = logger.create_log_record();
        record.set_severity_number(Severity::Error);
        record.set_severity_text("ERROR");
        record.set_body("checkout failed".into());
        logger.emit(record);
    });

    let meter = metrics.meter("fixture");
    meter.u64_counter("sdk_requests").build().add(count, &[]);
    meter.u64_gauge("sdk_depth").build().record(3, &[]);
    let latency = meter.u64_histogram("sdk_latency").build();
    latency.record(12, &[]);
    latency.record(42, &[]);

    logs.shutdown()?;
    traces.shutdown()?;
    metrics.shutdown()?;
    Ok(())
}

import logging
import os

from opentelemetry.exporter.otlp.proto.http._log_exporter import OTLPLogExporter
from opentelemetry.exporter.otlp.proto.http.metric_exporter import OTLPMetricExporter
from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from opentelemetry.sdk._logs import LoggerProvider, LoggingHandler
from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor
from opentelemetry.sdk.metrics import MeterProvider
from opentelemetry.sdk.metrics.export import InMemoryMetricReader, MetricExportResult
from opentelemetry.sdk.resources import Resource
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.trace import StatusCode

resource = Resource.create({"service.name": os.environ["OTEL_SERVICE_NAME"]})
traces = TracerProvider(resource=resource)
traces.add_span_processor(SimpleSpanProcessor(OTLPSpanExporter()))
logs = LoggerProvider(resource=resource)
logs.add_log_record_processor(SimpleLogRecordProcessor(OTLPLogExporter()))
logger = logging.getLogger("checkout")
logger.addHandler(LoggingHandler(logger_provider=logs))

reader = InMemoryMetricReader()
metrics = MeterProvider(resource=resource, metric_readers=[reader])
meter = metrics.get_meter("checkout")
with traces.get_tracer("checkout").start_as_current_span("checkout") as span:
    meter.create_counter("sdk_requests").add(int(os.environ["SDK_COUNT"]))
    meter.create_gauge("sdk_depth").set(3)
    latency = meter.create_histogram("sdk_latency")
    latency.record(12)
    latency.record(42)
    logger.error("checkout failed")
    span.set_status(StatusCode.ERROR)

exporter = OTLPMetricExporter()
if exporter.export(reader.get_metrics_data()) != MetricExportResult.SUCCESS:
    raise RuntimeError("metric export failed")
exporter.shutdown()
metrics.shutdown()
logs.shutdown()
traces.shutdown()

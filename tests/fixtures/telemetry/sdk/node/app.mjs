import { context, SpanStatusCode, trace } from '@opentelemetry/api';
import { SeverityNumber } from '@opentelemetry/api-logs';
import { OTLPLogExporter } from '@opentelemetry/exporter-logs-otlp-proto';
import { OTLPMetricExporter } from '@opentelemetry/exporter-metrics-otlp-proto';
import { OTLPTraceExporter } from '@opentelemetry/exporter-trace-otlp-proto';
import { resourceFromAttributes } from '@opentelemetry/resources';
import { LoggerProvider, SimpleLogRecordProcessor } from '@opentelemetry/sdk-logs';
import { MeterProvider, PeriodicExportingMetricReader } from '@opentelemetry/sdk-metrics';
import { BasicTracerProvider, SimpleSpanProcessor } from '@opentelemetry/sdk-trace-base';

const resource = resourceFromAttributes({ 'service.name': process.env.OTEL_SERVICE_NAME });
const traces = new BasicTracerProvider({
  resource,
  spanProcessors: [new SimpleSpanProcessor(new OTLPTraceExporter())],
});
const logs = new LoggerProvider({
  resource,
  processors: [new SimpleLogRecordProcessor(new OTLPLogExporter())],
});
const metrics = new MeterProvider({
  resource,
  readers: [new PeriodicExportingMetricReader({ exporter: new OTLPMetricExporter() })],
});

const span = traces.getTracer('fixture').startSpan('checkout');
logs.getLogger('fixture').emit({
  context: trace.setSpan(context.active(), span),
  severityNumber: SeverityNumber.ERROR,
  severityText: 'ERROR',
  body: 'checkout failed',
});
span.setStatus({ code: SpanStatusCode.ERROR });
span.end();

const meter = metrics.getMeter('fixture');
meter.createCounter('sdk_requests').add(Number(process.env.SDK_COUNT));
meter.createGauge('sdk_depth').record(3);
const latency = meter.createHistogram('sdk_latency');
latency.record(12);
latency.record(42);

await Promise.all([traces.shutdown(), logs.shutdown(), metrics.shutdown()]);

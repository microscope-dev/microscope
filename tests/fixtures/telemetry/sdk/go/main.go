package main

import (
	"context"
	"errors"
	"fmt"
	"os"
	"strconv"
	"time"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/exporters/otlp/otlplog/otlploghttp"
	"go.opentelemetry.io/otel/exporters/otlp/otlpmetric/otlpmetrichttp"
	"go.opentelemetry.io/otel/exporters/otlp/otlptrace/otlptracehttp"
	"go.opentelemetry.io/otel/log"
	sdklog "go.opentelemetry.io/otel/sdk/log"
	"go.opentelemetry.io/otel/sdk/metric"
	"go.opentelemetry.io/otel/sdk/trace"
)

func main() {
	if err := emit(context.Background()); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func emit(ctx context.Context) error {
	count, err := strconv.ParseInt(os.Getenv("SDK_COUNT"), 10, 64)
	if err != nil {
		return err
	}
	spans, err := otlptracehttp.New(ctx)
	if err != nil {
		return err
	}
	logs, err := otlploghttp.New(ctx)
	if err != nil {
		return err
	}
	metrics, err := otlpmetrichttp.New(ctx)
	if err != nil {
		return err
	}

	tp := trace.NewTracerProvider(trace.WithBatcher(spans))
	lp := sdklog.NewLoggerProvider(sdklog.WithProcessor(sdklog.NewBatchProcessor(logs)))
	mp := metric.NewMeterProvider(metric.WithReader(metric.NewPeriodicReader(metrics)))
	meter := mp.Meter("fixture")
	requests, err := meter.Int64Counter("sdk_requests")
	if err != nil {
		return err
	}
	depth, err := meter.Int64Gauge("sdk_depth")
	if err != nil {
		return err
	}
	latency, err := meter.Int64Histogram("sdk_latency")
	if err != nil {
		return err
	}

	spanCtx, span := tp.Tracer("fixture").Start(ctx, "checkout")
	span.SetStatus(codes.Error, "checkout failed")
	var record log.Record
	record.SetTimestamp(time.Now())
	record.SetSeverity(log.SeverityError)
	record.SetSeverityText("ERROR")
	record.SetBody(attribute.StringValue("checkout failed"))
	lp.Logger("fixture").Emit(spanCtx, record)
	span.End()

	requests.Add(ctx, count)
	depth.Record(ctx, 3)
	latency.Record(ctx, 12)
	latency.Record(ctx, 42)
	return errors.Join(lp.Shutdown(ctx), tp.Shutdown(ctx), mp.Shutdown(ctx))
}

//! All 15 built-in Microscope visualizers (10 debugger + 5 dashboard modules covering 18 marks),
//! written on `microscope-visualizer` marks and compiled to a single zero-import Wasm module.

mod bar_chart;
mod bitmap;
mod bits;
mod box_plot;
mod chart;
mod donut_chart;
mod events;
mod flame_graph;
mod heatmap;
mod histogram;
mod latency_budget;
mod line_plot;
mod profile;
mod scatter_plot;
mod series;
mod summary;

microscope_visualizer::visualizers! {
    "bar-chart" => bar_chart::draw,
    "bitmap" => bitmap::draw,
    "bits" => bits::draw,
    "box-plot" => box_plot::draw,
    "donut-chart" => donut_chart::draw,
    "flame-graph" => flame_graph::draw,
    "heatmap" => heatmap::draw,
    "histogram" => histogram::draw,
    "line-plot" => line_plot::draw,
    "scatter-plot" => scatter_plot::draw,
    "series" => series::draw,
    "latency-budget" => latency_budget::draw,
    "events" => events::draw,
    "profile" => profile::draw,
    "summary" => summary::draw,
}

#![no_main]

use libfuzzer_sys::fuzz_target;
use microscope_visual::{
    Palette, Payload, RasterOptions, RasterSession, decode_answer, hit_at, resolve_scene,
};

fuzz_target!(|data: &[u8]| {
    // Mix all bytes (not data[0], which is always even for DRAWING/CONTROLS) so light/dark,
    // 1x/2x scale, and dashboard Band row_count modes are all evenly reachable.
    let mix = data
        .iter()
        .fold(0u8, |acc, &b| acc.wrapping_mul(31).wrapping_add(b));
    let row_count = if mix & 1 == 0 { None } else { Some(1024) };
    let Ok(answer) = decode_answer(data, row_count) else {
        return;
    };
    let Payload::Drawing(drawing) = answer.payload else {
        return;
    };
    let palette = if mix & 2 == 0 {
        Palette::dark()
    } else {
        Palette::light()
    };
    let Ok(scene) = resolve_scene(&drawing, &palette) else {
        return;
    };
    let _ = hit_at(&scene, scene.width * 0.5, scene.height * 0.5);
    let _ = hit_at(&scene, 0.0, 0.0);
    // Cap fuzz backing pixels to 1 MiB (262,144 px) so fuzzer throughput stays high while
    // exercising every raster code path and work-cap boundary.
    let opts = RasterOptions {
        scale: if mix & 4 == 0 { 1.0 } else { 2.0 },
        max_pixels: 262_144,
    };
    let mut session = RasterSession::new();
    if let Ok(img) = session.rasterize_scene(&scene, opts) {
        debug_assert_eq!(
            img.rgba.len(),
            (img.width as usize) * (img.height as usize) * 4
        );
    }
});

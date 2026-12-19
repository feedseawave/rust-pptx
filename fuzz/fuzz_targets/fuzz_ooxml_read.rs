#![no_main]

use libfuzzer_sys::fuzz_target;
use rust_pptx::measure::ApproximateMeasurer;
use rust_pptx::ooxml_ops::validate_pptx_bytes;
use rust_pptx::ooxml_read::read_pptx_bytes;

fuzz_target!(|data: &[u8]| {
    let _ = validate_pptx_bytes(data);
    let _ = read_pptx_bytes(data, None);
    if data.len() <= 2 * 1024 * 1024 {
        let mut meas = ApproximateMeasurer::new();
        let _ = read_pptx_bytes(data, Some(&mut meas));
    }
});

#![no_main]

use libfuzzer_sys::fuzz_target;
use rust_pptx::measure::ApproximateMeasurer;
use rust_pptx::ooxml_ops::{
    FixOptions, ReplaceSpec, clean_pptx_bytes, fix_pptx_bytes, rearrange_pptx_bytes,
    replace_pptx_bytes,
};
use std::collections::BTreeMap;

fuzz_target!(|data: &[u8]| {
    if data.len() > 4 * 1024 * 1024 {
        return;
    }
    let _ = clean_pptx_bytes(data);
    let _ = rearrange_pptx_bytes(data, &[0, 0], false);

    let mut vars = BTreeMap::new();
    vars.insert("k".to_string(), "replacement".to_string());
    let spec = ReplaceSpec {
        variables: vars,
        shapes: BTreeMap::new(),
    };
    let _ = replace_pptx_bytes(data, &spec);

    let mut meas = ApproximateMeasurer::new();
    let opts = FixOptions {
        max_iters: 2,
        ..Default::default()
    };
    let _ = fix_pptx_bytes(data, &mut meas, &opts);
});

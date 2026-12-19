#![no_main]

use libfuzzer_sys::fuzz_target;
use rust_pptx::assets::load_asset_from_bytes;
use rust_pptx::ir::Deck;
use rust_pptx::security::reject_xml_dtd_and_check_depth;

fuzz_target!(|data: &[u8]| {
    if data.len() > 4 * 1024 * 1024 {
        return;
    }
    let _ = load_asset_from_bytes(data.to_vec());
    if let Ok(s) = std::str::from_utf8(data) {
        let _ = reject_xml_dtd_and_check_depth(s, "fuzz.xml");
        if let Ok(deck) = serde_json::from_str::<Deck>(s) {
            let _ = deck.validate();
        }
    }
});

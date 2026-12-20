use std::path::PathBuf;

/// Discover real Latin + CJK system fonts across Windows, Linux, and macOS
/// so integration tests run deterministically on all three CI OSes instead of
/// silently skipping outside Windows.
///
/// When `RUST_PPTX_REQUIRE_FONTS=1` is set (as in CI), missing fonts fail loudly.
#[allow(dead_code)]
pub fn discover_test_font_paths() -> Vec<PathBuf> {
    let win_candidates = [
        r"C:\Windows\Fonts\arial.ttf",
        r"C:\Windows\Fonts\arialbd.ttf",
        r"C:\Windows\Fonts\ariali.ttf",
        r"C:\Windows\Fonts\ariblk.ttf",
        r"C:\Windows\Fonts\georgia.ttf",
        r"C:\Windows\Fonts\georgiab.ttf",
        r"C:\Windows\Fonts\georgiai.ttf",
        r"C:\Windows\Fonts\georgiaz.ttf",
        r"C:\Windows\Fonts\STZHONGS.TTF",
        r"C:\Windows\Fonts\STSONG.TTF",
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\segoeuib.ttf",
        r"C:\Windows\Fonts\seguibl.ttf",
        r"C:\Windows\Fonts\Deng.ttf",
        r"C:\Windows\Fonts\Dengb.ttf",
        r"C:\Windows\Fonts\consola.ttf",
        r"C:\Windows\Fonts\consolab.ttf",
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyhbd.ttc",
    ];
    let mut found: Vec<PathBuf> = win_candidates
        .into_iter()
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .collect();

    if found.is_empty() {
        let unix_candidates = [
            // Linux (Ubuntu/Debian/Arch/Alpine Noto + Liberation + DejaVu)
            "/usr/share/fonts/truetype/liberation",
            "/usr/share/fonts/truetype/liberation2",
            "/usr/share/fonts/truetype/dejavu",
            "/usr/share/fonts/truetype/noto",
            "/usr/share/fonts/opentype/noto",
            "/usr/share/fonts/noto-cjk",
            // macOS (system Latin + CJK + monospace + serif)
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
            "/System/Library/Fonts/Supplemental/Arial Italic.ttf",
            "/System/Library/Fonts/Supplemental/Arial Black.ttf",
            "/System/Library/Fonts/Supplemental/Georgia.ttf",
            "/System/Library/Fonts/Supplemental/Georgia Bold.ttf",
            "/System/Library/Fonts/Supplemental/Georgia Italic.ttf",
            "/System/Library/Fonts/Supplemental/Georgia Bold Italic.ttf",
            "/System/Library/Fonts/Supplemental/Courier New.ttf",
            "/System/Library/Fonts/Supplemental/Courier New Bold.ttf",
            "/System/Library/Fonts/Supplemental/Songti.ttc",
            "/System/Library/Fonts/Helvetica.ttc",
            "/System/Library/Fonts/HelveticaNeue.ttc",
            "/System/Library/Fonts/Menlo.ttc",
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
            "/System/Library/Fonts/STHeiti Medium.ttc",
        ];
        found = unix_candidates
            .into_iter()
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .collect();
    }

    if found.is_empty() && std::env::var("RUST_PPTX_REQUIRE_FONTS").as_deref() == Ok("1") {
        panic!("RUST_PPTX_REQUIRE_FONTS=1 is set, but no system fonts were found on this host");
    }
    found
}

/// Compact font set (Sans + CJK) for fast non-showcase tests.
#[allow(dead_code)]
pub fn discover_basic_font_paths() -> Vec<PathBuf> {
    let win_basic = [
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\segoeuib.ttf",
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyhbd.ttc",
    ];
    let found: Vec<PathBuf> = win_basic
        .into_iter()
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .collect();
    if !found.is_empty() {
        return found;
    }
    discover_test_font_paths()
}

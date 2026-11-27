use regex::Regex;
use std::sync::LazyLock;

static FACTORY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bwindow\s*\[[^\]]*factory[^\]]*\]").expect("factory pattern")
});
static LOADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)/assets/module-(?:(?:aero|aggregate|decision|gateway|team)\.js|\$\{|['"`])|\bimport\s*\([^)]*\b(?:panel|moduleAsset)\b|\bscript\s*\.\s*src\s*=[^;\n]*\b(?:panel|moduleAsset)\b"#,
    )
    .expect("module script loading pattern")
});

pub(super) fn check(path: &str, source: &str, errors: &mut Vec<String>) {
    let Some(file) = path.strip_prefix("crates/emp-app/web/") else {
        return;
    };
    if file.starts_with("legacy-v2/")
        || !(file.ends_with(".js") || file.ends_with(".mjs") || file.ends_with(".html"))
    {
        return;
    }
    let loads = LOADER
        .find_iter(source)
        .filter(|_| file != "module-panel.js");
    for found in FACTORY.find_iter(source).chain(loads) {
        let line = source[..found.start()]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count()
            + 1;
        errors.push(format!(
            "[module-panel-boundary] {path}:{line}: 通过 <emp-module-panel> 打开模组面板，旧 factory 只允许在 web/legacy-v2/"
        ));
    }
}

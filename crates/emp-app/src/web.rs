use crate::http::auth::CLEAR_LEGACY_SESSION_COOKIE;
use crate::server::http::error::HttpReply;

pub const WEB_INDEX_BYTES: &[u8] = include_bytes!("../web/index.html");

pub(crate) fn asset_reply(path: &str) -> Option<HttpReply> {
    let bytes: &[u8] = match path {
        "/assets/i18n.js" => include_bytes!("../web/i18n.js"),
        "/assets/copy-core.js" => include_bytes!("../web/copy-core.js"),
        "/assets/copy-services.js" => include_bytes!("../web/copy-services.js"),
        "/assets/copy-models.js" => include_bytes!("../web/copy-models.js"),
        "/assets/copy-reports.js" => include_bytes!("../web/copy-reports.js"),
        "/assets/copy-transfers.js" => include_bytes!("../web/copy-transfers.js"),
        "/assets/copy-tutorials.js" => include_bytes!("../web/copy-tutorials.js"),
        "/assets/tutorials.js" => include_bytes!("../web/tutorials.js"),
        "/assets/tutorials.css" => include_bytes!("../web/tutorials.css"),
        "/assets/guide.css" => include_bytes!("../web/guide.css"),
        "/assets/copy-notifications.js" => include_bytes!("../web/copy-notifications.js"),
        "/assets/feedback.js" => include_bytes!("../web/feedback.js"),
        "/assets/feedback.css" => include_bytes!("../web/feedback.css"),
        "/assets/notifications.js" => include_bytes!("../web/notifications.js"),
        "/assets/notifications.css" => include_bytes!("../web/notifications.css"),
        "/assets/copy-recovery.js" => include_bytes!("../web/copy-recovery.js"),
        "/assets/service-presentation.js" => include_bytes!("../web/service-presentation.js"),
        "/assets/service-presentation.css" => include_bytes!("../web/service-presentation.css"),
        "/assets/migration-view.js" => include_bytes!("../web/migration-view.js"),
        "/assets/migration.js" => include_bytes!("../web/migration.js"),
        "/assets/migration.css" => include_bytes!("../web/migration.css"),
        "/assets/subscription-settings.js" => include_bytes!("../web/subscription-settings.js"),
        "/assets/model-manager.js" => include_bytes!("../web/model-manager.js"),
        "/assets/service-list.js" => include_bytes!("../web/service-list.js"),
        "/assets/app-icon.js" => include_bytes!("../web/app-icon.js"),
        "/assets/app-icon.css" => include_bytes!("../web/app-icon.css"),
        "/assets/emp-icon.png" => crate::services::app_icon::DEFAULT_PNG,
        "/assets/emp-icon-mono.svg" => {
            include_bytes!("../../../assets/branding/native/easy-multi-provider-tray.svg")
        }
        "/assets/provider-balances.js" => include_bytes!("../web/provider-balances.js"),
        "/assets/cpa-quota.js" => include_bytes!("../web/cpa-quota.js"),
        "/assets/service-usage.js" => include_bytes!("../web/service-usage.js"),
        "/assets/service-connections.js" => include_bytes!("../web/service-connections.js"),
        "/assets/service-chooser.js" => include_bytes!("../web/service-chooser.js"),
        "/assets/service-icons.js" => include_bytes!("../web/service-icons.js"),
        "/assets/service-list.css" => include_bytes!("../web/service-list.css"),
        "/assets/updates.js" => include_bytes!("../web/updates.js"),
        "/assets/release-notes.js" => include_bytes!("../web/release-notes.js"),
        "/assets/catalog-display.js" => include_bytes!("../web/catalog-display.js"),
        "/assets/model-editor.js" => include_bytes!("../web/model-editor.js"),
        "/assets/context-help.js" => include_bytes!("../web/context-help.js"),
        "/assets/account-details.js" => include_bytes!("../web/account-details.js"),
        "/assets/account-import.js" => include_bytes!("../web/account-import.js"),
        "/assets/call-outcomes.js" => include_bytes!("../web/call-outcomes.js"),
        "/assets/call-reports.js" => include_bytes!("../web/call-reports.js"),
        "/assets/report-query.js" => include_bytes!("../web/report-query.js"),
        "/assets/period-controls.js" => include_bytes!("../web/period-controls.js"),
        "/assets/usage-report.js" => include_bytes!("../web/usage-report.js"),
        "/assets/management-events.js" => include_bytes!("../web/management-events.js"),
        "/assets/management-client.js" => include_bytes!("../web/management-client.js"),
        "/assets/copy-keys.js" => include_bytes!("../web/copy-keys.js"),
        "/assets/emp-keys.js" => include_bytes!("../web/emp-keys.js"),
        "/assets/quota-history.js" => include_bytes!("../web/quota-history.js"),
        "/assets/quota-display.js" => include_bytes!("../web/quota-display.js"),
        "/assets/copy-modules.js" => include_bytes!("../web/copy-modules.js"),
        "/assets/module-panel.js" => include_bytes!("../web/module-panel.js"),
        "/assets/module-settings.js" => include_bytes!("../web/module-settings.js"),
        "/assets/config-draft.js" => include_bytes!("../web/config-draft.js"),
        "/assets/settings.js" => include_bytes!("../web/settings.js"),
        "/assets/copy-storage.js" => include_bytes!("../web/copy-storage.js"),
        "/assets/storage.js" => include_bytes!("../web/storage.js"),
        "/assets/collaboration-comparison.js" => {
            include_bytes!("../web/collaboration-comparison.js")
        }
        "/assets/routing-settings.js" => include_bytes!("../web/routing-settings.js"),
        "/assets/ultra-settings.js" => include_bytes!("../web/ultra-settings.js"),
        "/assets/copy-login.js" => include_bytes!("../web/copy-login.js"),
        "/assets/copy-lan.js" => include_bytes!("../web/copy-lan.js"),
        "/assets/migration-lan.js" => include_bytes!("../web/migration-lan.js"),
        "/assets/native-login.js" => include_bytes!("../web/native-login.js"),
        "/assets/diagnostics.js" => include_bytes!("../web/diagnostics.js"),
        "/assets/style.css" => include_bytes!("../web/style.css"),
        "/assets/brand-colors.js" => include_bytes!("../web/brand-colors.js"),
        "/assets/interactions.js" => include_bytes!("../web/interactions.js"),
        "/assets/motion.js" => include_bytes!("../web/motion.js"),
        "/assets/performance-chart.js" => include_bytes!("../web/performance-chart.js"),
        "/assets/performance.js" => include_bytes!("../web/performance.js"),
        "/assets/request-errors.js" => include_bytes!("../web/request-errors.js"),
        "/assets/service-errors.js" => include_bytes!("../web/service-errors.js"),
        "/assets/statistics.js" => include_bytes!("../web/statistics.js"),
        "/assets/annual-recap.js" => include_bytes!("../web/annual-recap.js"),
        "/assets/copy-annual-recap.js" => include_bytes!("../web/copy-annual-recap.js"),
        "/assets/annual-recap-art.js" => include_bytes!("../web/annual-recap-art.js"),
        "/assets/annual-recap-data.js" => include_bytes!("../web/annual-recap-data.js"),
        "/assets/annual-recap-ticket.js" => include_bytes!("../web/annual-recap-ticket.js"),
        "/assets/annual-recap.css" => include_bytes!("../web/annual-recap.css"),
        "/assets/recap-calendar.js" => include_bytes!("../web/recap-calendar.js"),
        "/assets/recap-overview.js" => include_bytes!("../web/recap-overview.js"),
        "/assets/recap-overview.css" => include_bytes!("../web/recap-overview.css"),
        "/assets/session-bills.js" => include_bytes!("../web/session-bills.js"),
        "/assets/usage-data.js" => include_bytes!("../web/usage-data.js"),
        "/assets/presentation.css" => include_bytes!("../web/presentation.css"),
        _ => return None,
    };
    let content_type = if path.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if path.ends_with(".png") {
        "image/png"
    } else if path.ends_with(".svg") {
        "image/svg+xml"
    } else if path.ends_with(".gif") {
        "image/gif"
    } else {
        "text/javascript; charset=utf-8"
    };
    Some(
        HttpReply::new(200, bytes)
            .with_content_type(content_type)
            .with_header("Cache-Control", "no-store"),
    )
}

/// Serve secret-free UI without authentication; its script exchanges a one-use bootstrap
/// token for a session in origin-scoped storage, and responses expire legacy cookies.
pub(crate) fn ui_reply() -> HttpReply {
    HttpReply::new(200, WEB_INDEX_BYTES)
        .with_content_type("text/html; charset=utf-8")
        .with_header("Cache-Control", "no-store")
        .with_header("Referrer-Policy", "no-referrer")
        .with_header("Set-Cookie", CLEAR_LEGACY_SESSION_COOKIE)
}

pub(crate) const VISION_TEST_IMAGE_BYTES: &[u8] = include_bytes!("../web/vision-test-icon.png");

/// One second of stereo speech: "Front left" on the left channel, then "Front right" on the right.
pub(crate) const AUDIO_TEST_WAV_BYTES: &[u8] = include_bytes!("../web/audio-test-channels.wav");

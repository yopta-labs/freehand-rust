//! Bundled assets shared by the browser UI and the desktop client.

pub struct StaticAsset {
    pub content_type: &'static str,
    pub bytes: &'static [u8],
}

const INDEX_HTML: &str = include_str!("../../../../web/index.html");

pub fn render_index_html(web_theme: Option<&str>) -> String {
    match web_theme.unwrap_or("dark") {
        "light" => INDEX_HTML.replacen(
            "<html lang=\"en\">",
            "<html lang=\"en\" data-theme=\"light\">",
            1,
        ),
        "system" => INDEX_HTML.to_string(),
        _ => INDEX_HTML.replacen(
            "<html lang=\"en\">",
            "<html lang=\"en\" data-theme=\"dark\">",
            1,
        ),
    }
}

pub fn lookup_static_asset(name: &str) -> Option<StaticAsset> {
    // Embed language packs but send only the one requested. No filesystem paths from URLs.
    let locale: Option<&'static [u8]> = match name {
        "locale-de.js" => Some(include_bytes!("../../../../web/locale-de.js")),
        "locale-es.js" => Some(include_bytes!("../../../../web/locale-es.js")),
        "locale-fr.js" => Some(include_bytes!("../../../../web/locale-fr.js")),
        "locale-id.js" => Some(include_bytes!("../../../../web/locale-id.js")),
        "locale-it.js" => Some(include_bytes!("../../../../web/locale-it.js")),
        "locale-ja.js" => Some(include_bytes!("../../../../web/locale-ja.js")),
        "locale-ko.js" => Some(include_bytes!("../../../../web/locale-ko.js")),
        "locale-pl.js" => Some(include_bytes!("../../../../web/locale-pl.js")),
        "locale-pt-BR.js" => Some(include_bytes!("../../../../web/locale-pt-BR.js")),
        "locale-ru.js" => Some(include_bytes!("../../../../web/locale-ru.js")),
        "locale-tr.js" => Some(include_bytes!("../../../../web/locale-tr.js")),
        "locale-uk.js" => Some(include_bytes!("../../../../web/locale-uk.js")),
        "locale-vi.js" => Some(include_bytes!("../../../../web/locale-vi.js")),
        "locale-zh.js" => Some(include_bytes!("../../../../web/locale-zh.js")),
        "locale-zh-TW.js" => Some(include_bytes!("../../../../web/locale-zh-TW.js")),
        _ => None,
    };
    if let Some(bytes) = locale {
        return Some(StaticAsset {
            content_type: "text/javascript; charset=utf-8",
            bytes,
        });
    }
    let (ct, bytes): (&'static str, &'static [u8]) = match name {
        "app.css" => (
            "text/css; charset=utf-8",
            include_bytes!("../../../../web/app.css"),
        ),
        "app.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../../../web/app.js"),
        ),
        "auth.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../../../web/auth.js"),
        ),
        "favicon.svg" => (
            "image/svg+xml",
            include_bytes!("../../../../web/favicon.svg"),
        ),
        "file-icons.LICENSE" => (
            "text/plain; charset=utf-8",
            include_bytes!("../../../../web/file-icons.LICENSE"),
        ),
        "file-icons.css" => (
            "text/css; charset=utf-8",
            include_bytes!("../../../../web/file-icons.css"),
        ),
        "file-icons.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../../../web/file-icons.js"),
        ),
        "i18n.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../../../web/i18n.js"),
        ),
        "logo-on-dark.svg" => (
            "image/svg+xml",
            include_bytes!("../../../../web/logo-on-dark.svg"),
        ),
        "logo-on-light.svg" => (
            "image/svg+xml",
            include_bytes!("../../../../web/logo-on-light.svg"),
        ),
        "md.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../../../web/md.js"),
        ),
        "panels.css" => (
            "text/css; charset=utf-8",
            include_bytes!("../../../../web/panels.css"),
        ),
        "panels.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../../../web/panels.js"),
        ),
        "pen.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../../../web/pen.js"),
        ),
        "splash.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../../../web/splash.js"),
        ),
        "splash.svg" => (
            "image/svg+xml",
            include_bytes!("../../../../web/splash.svg"),
        ),
        "state.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../../../web/state.js"),
        ),
        "questions.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../../../web/questions.js"),
        ),
        "suggestions.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../../../web/suggestions.js"),
        ),
        "terminal.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../../../web/terminal.js"),
        ),
        "timeline.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../../../web/timeline.js"),
        ),
        "welcome-motion.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../../../web/welcome-motion.js"),
        ),
        "welcome-tagline.svg" => (
            "image/svg+xml",
            include_bytes!("../../../../web/welcome-tagline.svg"),
        ),
        "workbench.css" => (
            "text/css; charset=utf-8",
            include_bytes!("../../../../web/workbench.css"),
        ),
        "workbench.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../../../web/workbench.js"),
        ),
        _ => return None,
    };
    Some(StaticAsset {
        content_type: ct,
        bytes,
    })
}

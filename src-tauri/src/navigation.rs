//! Every page load in the app's windows: the app's own pages load, a web
//! page opens in the user's browser, and nothing else loads.

use tauri::{Manager as _, Runtime, Url, plugin::TauriPlugin};

#[derive(Debug, PartialEq, Eq)]
enum Destination {
    App,
    Browser,
    Refused,
}

fn destination(url: &Url, app: &Url) -> Destination {
    let same = url.scheme() == app.scheme()
        && url.host_str() == app.host_str()
        && url.port_or_known_default() == app.port_or_known_default();
    if same {
        Destination::App
    } else if matches!(url.scheme(), "http" | "https") {
        Destination::Browser
    } else {
        Destination::Refused
    }
}

fn app_origin<R: Runtime>(webview: &tauri::Webview<R>) -> Url {
    let dev = webview.config().build.dev_url.clone();
    match dev {
        Some(url) if tauri::is_dev() => url,
        _ => Url::parse("tauri://localhost").expect("a fixed address"),
    }
}

pub fn guard<R: Runtime>() -> TauriPlugin<R> {
    tauri::plugin::Builder::new("navigation")
        .on_navigation(
            |webview, url| match destination(url, &app_origin(webview)) {
                Destination::App => true,
                Destination::Browser => {
                    if let Err(e) = tauri_plugin_opener::open_url(url.as_str(), None::<&str>) {
                        tracing::warn!("could not open {url} in the browser: {e}");
                    }
                    false
                }
                Destination::Refused => {
                    tracing::warn!("refused to load {url} in the app window");
                    false
                }
            },
        )
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to(url: &str, app: &str) -> Destination {
        destination(&Url::parse(url).unwrap(), &Url::parse(app).unwrap())
    }

    #[test]
    fn the_app_s_own_pages_load_and_a_web_page_goes_to_the_browser() {
        for app in ["tauri://localhost", "http://localhost:1420"] {
            assert_eq!(to(&format!("{app}/"), app), Destination::App);
            assert_eq!(to(&format!("{app}/docengine.html"), app), Destination::App);
            assert_eq!(to(&format!("{app}/#fn-1"), app), Destination::App);
            assert_eq!(to("https://example.com/a", app), Destination::Browser);
            assert_eq!(to("http://example.com", app), Destination::Browser);
        }
    }

    #[test]
    fn another_local_server_is_a_web_page_not_the_app() {
        let app = "http://localhost:1420";
        assert_eq!(to("http://localhost:8080/", app), Destination::Browser);
        assert_eq!(to("http://127.0.0.1:1420/", app), Destination::Browser);
        assert_eq!(
            to("http://localhost:1420/", "tauri://localhost"),
            Destination::Browser
        );
    }

    #[test]
    fn nothing_else_loads() {
        for url in [
            "file:///etc/hosts",
            "mailto:someone@example.com",
            "about:blank",
            "data:text/html,hello",
            "x-apple.systempreferences:com.apple.Notifications-Settings.extension",
        ] {
            assert_eq!(to(url, "tauri://localhost"), Destination::Refused, "{url}");
        }
    }
}

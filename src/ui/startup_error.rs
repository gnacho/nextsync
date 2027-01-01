//! The window shown when the settings file does not load (issue #398).
//!
//! Nothing can start without the settings, and the file is left as it is. The
//! window also opens when NextSync was started at sign-in: otherwise the
//! synchronization would stop and nobody would be told.

use std::path::Path;

use crate::storage::config::ConfigError;
use crate::util::i18n::t;

/// Build the window. It keeps the application running until it is closed.
pub fn startup_error_window(
    application: &libadwaita::Application,
    path: Option<&Path>,
    error: &ConfigError,
) -> libadwaita::ApplicationWindow {
    let close = gtk4::Button::builder()
        .label(t("Close"))
        .halign(gtk4::Align::Center)
        .css_classes(["pill"])
        .action_name("window.close")
        .build();
    let page = libadwaita::StatusPage::builder()
        .icon_name("dialog-error-symbolic")
        .title(t("Could not load the configuration"))
        .description(glib::markup_escape_text(&description(path, error)))
        .child(&close)
        .build();
    let toolbar = libadwaita::ToolbarView::new();
    toolbar.add_top_bar(&libadwaita::HeaderBar::new());
    toolbar.set_content(Some(&page));
    libadwaita::ApplicationWindow::builder()
        .application(application)
        .title(t("NextSync"))
        .default_width(560)
        .default_height(480)
        .content(&toolbar)
        .build()
}

fn description(path: Option<&Path>, error: &ConfigError) -> String {
    let error = error.localized();
    let path = path.map(|path| path.display().to_string());
    // Errors reading the file already have its path.
    let path = path.filter(|path| !error.contains(path.as_str()));
    let note = t("Nothing is being synchronized. The file has not been changed: fix it or move it away, then open NextSync again.");
    [path.as_deref(), Some(&error), Some(note)]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::config::ConfigStore;
    use crate::util::i18n::{reset_locale, set_locale, Locale};
    use libadwaita::prelude::*;

    #[test]
    fn the_window_names_the_file_and_the_error() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a & b").join("settings.json");
            std::fs::create_dir(path.parent().unwrap()).unwrap();
            let store = ConfigStore::with_path(path.clone());
            let application = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();

            for (content, reason) in [
                ("{broken", "line 1"),
                (r#"{"schema_version": 99}"#, "schema 99"),
            ] {
                std::fs::write(&path, content).unwrap();
                let error = store.load().unwrap_err();
                let text = description(Some(&path), &error);
                assert_eq!(text.matches(path.to_str().unwrap()).count(), 1, "{text}");
                assert!(text.contains(reason), "{text}");

                let window = startup_error_window(&application, Some(&path), &error);
                let page = window
                    .content()
                    .and_downcast::<libadwaita::ToolbarView>()
                    .and_then(|toolbar| toolbar.content())
                    .and_downcast::<libadwaita::StatusPage>()
                    .unwrap();
                assert_eq!(page.description().unwrap(), glib::markup_escape_text(&text));
                window.destroy();
                assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
            }
            reset_locale();
        });
    }
}

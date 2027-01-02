//! NextSync - Nextcloud desktop client for GNOME, rewritten in Rust.
//!
//! Thin binary launcher: builds the libadwaita application, loads the
//! configuration, starts the account runtimes, presents the main window and
//! registers the StatusNotifier tray. All logic lives in the `nextsync`
//! library.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use gio::prelude::*;
use libadwaita::prelude::*;

use nextsync::core::account_runtime::AccountManager;
use nextsync::core::autostart;
use nextsync::core::debounce::GlibTimeoutSource;
use nextsync::nextcloud::credentials::CredentialsStore;
use nextsync::nextcloud::push::NotifyPushClient;
use nextsync::state::StateSnapshot;
use nextsync::storage::config::{ConfigError, ConfigStore};
use nextsync::ui::main_window::MainWindow;
use nextsync::ui::startup_error::startup_error_window;
use nextsync::ui::tray::{Tray, TrayCallbacks};

const APPLICATION_ID: &str = "io.github.gnacho.nextsync";

/// Shared holder for the main window, built once in `startup` and presented
/// on every `activate` (the canonical GTK flow).
type WindowSlot = Rc<RefCell<Option<Rc<RefCell<MainWindow>>>>>;

/// Shared holder for the tray, kept alive for the whole session.
type TraySlot = Rc<RefCell<Option<Tray>>>;

/// Shared holder for the tray's state subscription.
type TraySubscriptionSlot = Rc<RefCell<Option<nextsync::state::Subscription>>>;

/// Whether an activation shows the window. Only the first one of a process
/// started with `--background` does not: later ones come from the user opening
/// the app again, which may be the only way in when there is no tray.
fn presents_window(background: &std::cell::Cell<bool>) -> bool {
    !background.replace(false)
}

/// The `--background` option and the `activate` of the single instance.
///
/// A launch made while the app is already running only forwards `activate`,
/// not its options, so one carrying `--background` must stop before that or it
/// would raise the window (issue #408).
fn connect_launch(
    application: &libadwaita::Application,
    window: impl Fn() -> Option<gtk4::Window> + 'static,
) {
    // Autostart (--background): start minimized to the tray instead of
    // presenting the window. The tray's Open action raises it later.
    let background = Rc::new(std::cell::Cell::new(false));
    application.add_main_option(
        "background",
        glib::Char(0),
        glib::OptionFlags::NONE,
        glib::OptionArg::None,
        "Start in the background (autostart)",
        None,
    );
    {
        let background = background.clone();
        application.connect_handle_local_options(move |application, options| {
            if options.contains("background") {
                background.set(true);
                // On a registration error `run` tries again and reports it.
                if application.register(gio::Cancellable::NONE).is_ok() && application.is_remote() {
                    return std::ops::ControlFlow::Break(glib::ExitCode::SUCCESS);
                }
            }
            std::ops::ControlFlow::Continue(())
        });
    }
    application.connect_activate(move |application| {
        if let Some(window) = window() {
            if presents_window(&background) {
                window.present();
            }
        } else if let Some(error_window) = application.active_window() {
            // There is no main window when startup failed.
            error_window.present();
        }
    });
}

fn main() {
    let application = libadwaita::Application::builder()
        .application_id(APPLICATION_ID)
        .build();

    // App-wide style: the folder rows show their title in bold (issue #78).
    // The internal title label has no public handle, so the weight is set
    // through CSS on every folder-source row.
    if let Some(display) = gtk4::gdk::Display::default() {
        let provider = gtk4::CssProvider::new();
        provider.load_from_bytes(&gtk4::glib::Bytes::from(
            concat!(
                "row.folder-source .title label { font-weight: 700; }",
                // The slim run bar under a syncing folder row (issue #90):
                // green trough and fill, minimal height.
                "progressbar.nextsync-run-bar trough { background: alpha(@success_color, 0.25); min-height: 3px; }",
                "progressbar.nextsync-run-bar progress { background: @success_color; min-height: 3px; border-radius: 2px; }",
            )
            .as_bytes(),
        ));
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }

    let window_slot: WindowSlot = Rc::new(RefCell::new(None));
    let tray_slot: TraySlot = Rc::new(RefCell::new(None));
    let tray_subscription: TraySubscriptionSlot = Rc::new(RefCell::new(None));
    let startup_failed = Rc::new(std::cell::Cell::new(false));

    {
        let window_slot = window_slot.clone();
        let tray_slot = tray_slot.clone();
        let tray_subscription = tray_subscription.clone();
        let startup_failed = startup_failed.clone();
        application.connect_startup(move |application| {
            let app = application
                .downcast_ref::<libadwaita::Application>()
                .unwrap();
            // The window keeps the application running until it is closed.
            let give_up = |path: Option<&std::path::Path>, error: &ConfigError| {
                startup_failed.set(true);
                startup_error_window(app, path, error).present();
            };
            let config_store = match ConfigStore::new() {
                Ok(store) => store,
                Err(error) => {
                    eprintln!("Could not locate configuration: {error}");
                    return give_up(None, &error);
                }
            };
            let config = match config_store.load() {
                Ok(config) => config,

                Err(error) => {
                    eprintln!("Could not load configuration: {error}");
                    return give_up(Some(config_store.path()), &error);
                }
            };

            // Under Flatpak only the portal can register the entry, and the
            // switch is on by default: ask, and store a refusal.
            if nextsync::util::paths::is_flatpak() && config.general.autostart {
                let store = config_store.clone();
                glib::spawn_future_local(async move {
                    if autostart::request_portal_autostart(true).await == Some(false) {
                        autostart::store_autostart(&store, false);
                    }
                });
            }

            let source: Rc<RefCell<dyn nextsync::core::debounce::TimeoutSource>> =
                Rc::new(RefCell::new(GlibTimeoutSource::new()));
            let logger = nextsync::core::log::LogBuffer::new();
            let mut account_manager = AccountManager::new(source);
            account_manager.start(&config);
            let aggregate = account_manager.aggregate_state();
            // Feed the activity/recent log from every folder's finished runs
            // and raise desktop notifications for problem outcomes. This runs
            // before the filesystem watchers are wired so the watcher can write
            // its own start-up failures to the log (issue #378).
            let notifier: std::rc::Rc<dyn nextsync::core::notifications::DesktopNotifier> =
                std::rc::Rc::new(nextsync::core::notifications::FreedesktopNotifier);
            let notifications_enabled = config.general.show_notifications;
            account_manager.connect_logger(nextsync::core::account_runtime::ActivitySink {
                logger: logger.clone(),
                notifier: Some(notifier.clone()),
                notifications_enabled,
            });
            // Start the per-folder filesystem watchers and progress forwarders
            // (main-loop consumers, production only).
            account_manager.connect_all_glue();

            // Show the server's own notifications (shares, comments, mentions)
            // as desktop notifications when the preference is on (issue #31).
            // One watcher per Nextcloud account: OpenCloud has no notifications
            // API. Its own predicate since issue #346: OpenCloud does have a
            // remote change channel now, which says nothing about this one.
            // The notify_push `notify_notification` hint pokes the watcher for
            // near-instant delivery; a periodic poll covers the rest. The
            // watchers stay alive through their GLib timers and the push hook.
            for runtime in account_manager.runtimes().values() {
                if !nextsync::nextcloud::push::server_notifications_supported(
                    runtime.account.provider,
                ) {
                    continue;
                }
                let watcher = std::rc::Rc::new(
                    nextsync::core::server_notifications::ServerNotificationWatcher::new(
                        config_store.clone(),
                        runtime.account.id.clone(),
                        runtime.account.server_url.clone(),
                        runtime.account.login_name.clone(),
                        notifier.clone(),
                        logger.clone(),
                    ),
                );
                runtime.set_on_server_notification(std::rc::Rc::new({
                    let watcher = std::rc::Rc::clone(&watcher);
                    move || watcher.poke()
                }));
                watcher.start();
            }

            // Wire notify_push for every account that has a push client,
            // resolving the keyring password off the main thread so the
            // startup stays instant. A locked/missing credential just leaves
            // the client disabled (remote_interval still polls). The client
            // handle is shared with the runtime, so configuring the clone
            // reaches the running push channel.
            {
                let push_clients: Vec<(NotifyPushClient, String, String, String, bool)> =
                    account_manager
                        .runtimes()
                        .values()
                        .filter_map(|runtime| {
                            runtime.push_client().map(|client| {
                                (
                                    client,
                                    runtime.account.id.clone(),
                                    runtime.account.server_url.clone(),
                                    runtime.account.login_name.clone(),
                                    runtime.account.sync.remote_push_enabled,
                                )
                            })
                        })
                        .collect();
                for (client, account_id, server, username, enabled) in push_clients {
                    let server_for_lookup = server.clone();
                    let username_for_lookup = username.clone();
                    let task = gio::spawn_blocking(move || {
                        CredentialsStore::get_for_account(
                            &account_id,
                            &server_for_lookup,
                            &username_for_lookup,
                        )
                    });
                    glib::spawn_future_local(async move {
                        if let Ok(Ok(Some(password))) = task.await {
                            client.configure(&server, &username, &password, enabled);
                        }
                    });
                }
            }

            // `show_about` lives on `MainWindow`, so it needs the shared cell
            // that does not exist until the `Rc` is built. `new_cyclic` hands
            // us a `Weak` during construction so the header-button callback can
            // be wired up front (the button fires long after construction).
            let main_window: Rc<RefCell<MainWindow>> =
                Rc::new_cyclic(|weak: &Weak<RefCell<MainWindow>>| {
                    let on_show_about: Option<Rc<dyn Fn()>> = Some(Rc::new({
                        let weak = weak.clone();
                        move || {
                            if let Some(main) = weak.upgrade() {
                                main.borrow_mut().show_about();
                            }
                        }
                    }));
                    RefCell::new(MainWindow::new(
                        app,
                        config,
                        config_store,
                        account_manager,
                        logger,
                        on_show_about,
                        weak.clone(),
                    ))
                });
            let weak = Rc::downgrade(&main_window);
            main_window
                .borrow_mut()
                .install_settings_handler(weak.clone());
            main_window
                .borrow_mut()
                .install_add_account_handler(Rc::downgrade(&main_window));
            // Keep the tray label in sync with the global pause state
            // (issue #42).
            {
                let tray_slot = tray_slot.clone();
                main_window
                    .borrow_mut()
                    .install_pause_all_handler(Rc::new(move |paused| {
                        if let Some(tray) = tray_slot.borrow_mut().as_mut() {
                            tray.update_all_paused(paused);
                        }
                    }));
            }
            *window_slot.borrow_mut() = Some(main_window.clone());
            // Proactive desktop notification for the deletion guard (issue
            // #203): raises a critical notification when a folder's guard flags
            // a mass deletion and routes "Review Now" back to this window.
            main_window
                .borrow()
                .install_delete_review_handler(notifier.clone(), Rc::downgrade(&main_window));

            // Register the tray (best effort; the app works without one).
            let tray_callbacks = TrayCallbacks {
                open_window: Rc::new({
                    let weak = weak.clone();
                    move || {
                        if let Some(main) = weak.upgrade() {
                            main.borrow().window().present();
                        }
                    }
                }),
                open_settings: Rc::new({
                    let weak = weak.clone();
                    move || {
                        if let Some(main) = weak.upgrade() {
                            main.borrow_mut().show_preferences();
                        }
                    }
                }),
                open_conflicts: Some(Rc::new({
                    let weak = weak.clone();
                    move || {
                        if let Some(main) = weak.upgrade() {
                            main.borrow_mut().show_conflicts();
                        }
                    }
                })),
                // Issue #155: the same About dialog the hamburger menu opens.
                // With minimize-to-tray the main window may be hidden; the
                // dialog is transient for it and GTK still presents it on its
                // own, so no standalone fallback is needed.
                open_about: Rc::new({
                    let weak = weak.clone();
                    move || {
                        if let Some(main) = weak.upgrade() {
                            main.borrow_mut().show_about();
                        }
                    }
                }),
                pause_all: Rc::new({
                    let weak = weak.clone();
                    move |paused| {
                        if let Some(main) = weak.upgrade() {
                            main.borrow_mut().set_all_accounts_paused(paused);
                        }
                    }
                }),
                all_paused: Rc::new({
                    let weak = weak.clone();
                    move || {
                        weak.upgrade()
                            .map(|main| main.borrow().all_accounts_paused())
                            .unwrap_or(false)
                    }
                }),
                quit: Rc::new({
                    let app = app.clone();
                    move || app.quit()
                }),
            };
            let initial = aggregate.snapshot().state;
            match Tray::new(initial, tray_callbacks) {
                Ok(tray) => {
                    // Minimize to tray: with a tray registered, closing the
                    // main window hides it instead of quitting (issue #34).
                    main_window.borrow().set_tray_active(true);
                    let aggregate = aggregate.clone();
                    let tray_slot_for_sub = tray_slot.clone();
                    let subscription = aggregate.subscribe(move |snapshot: &StateSnapshot| {
                        if let Some(tray) = tray_slot_for_sub.borrow_mut().as_mut() {
                            tray.update_state(snapshot.state);
                        }
                    });
                    // Keep the tray and its state subscription alive.
                    *tray_slot.borrow_mut() = Some(tray);
                    tray_subscription.borrow_mut().replace(subscription);
                }
                Err(error) => {
                    // No DBus session bus or StatusNotifierHost: keep running
                    // without a tray.
                    eprintln!("nextsync: tray unavailable ({error:?}), continuing without it");
                }
            }
        });
    }

    connect_launch(&application, move || {
        window_slot
            .borrow()
            .as_ref()
            .map(|main| main.borrow().window().clone().upcast())
    });

    application.run();
    if startup_failed.get() {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::{connect_launch, presents_window};
    use libadwaita::prelude::*;
    use std::cell::{Cell, RefCell};
    use std::process::Command;
    use std::rc::Rc;
    use std::time::Duration;

    const ROLE: &str = "NEXTSYNC_TEST_LAUNCH_ROLE";
    const TEST_ID: &str = "io.github.gnacho.nextsync.LaunchTest";
    const TEST_NAME: &str = "tests::a_later_launch_presents_the_window_unless_in_background";
    const CHECKED: &str = "launch behaviour checked";
    const DEADLINE: Duration = Duration::from_secs(60);

    /// A failed check inside the main loop would leave it running for good,
    /// so a process of this test ends on the first panic or after `DEADLINE`.
    fn never_hang() {
        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            report(info);
            std::process::exit(101);
        }));
        std::thread::spawn(|| {
            std::thread::sleep(DEADLINE);
            eprintln!("the launch test did not finish within {DEADLINE:?}");
            std::process::exit(101);
        });
    }

    /// This test binary again, running only the two-process test in `role`.
    fn test_command(mut command: Command, role: &str) -> Command {
        command
            .args([TEST_NAME, "--exact", "--nocapture"])
            .env(ROLE, role);
        command
    }

    /// Run a further launch while this process keeps serving its main loop.
    async fn launch_again(role: &str) {
        let binary = std::env::current_exe().unwrap();
        let mut child = test_command(Command::new(binary), role).spawn().unwrap();
        for _ in 0..600 {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "the second launch failed");
                // Let its activate, if any, be delivered.
                gtk4::glib::timeout_future(Duration::from_millis(500)).await;
                return;
            }
            gtk4::glib::timeout_future(Duration::from_millis(50)).await;
        }
        let _ = child.kill();
        panic!("the second launch did not exit");
    }

    fn running_instance() {
        if gtk4::init().is_err() {
            // The parent fails for lack of `CHECKED` when one is required.
            println!("skipped: no display available");
            return;
        }
        let application = libadwaita::Application::builder()
            .application_id(TEST_ID)
            .build();
        let slot: Rc<RefCell<Option<gtk4::Window>>> = Rc::default();
        {
            let slot = slot.clone();
            application.connect_startup(move |application| {
                let window = gtk4::ApplicationWindow::new(application);
                *slot.borrow_mut() = Some(window.upcast());
            });
        }
        connect_launch(&application, {
            let slot = slot.clone();
            move || slot.borrow().clone()
        });
        let checked = Rc::new(Cell::new(false));
        // `startup` runs inside `run`, so the checks wait on the main loop.
        {
            let checked = checked.clone();
            let application = application.clone();
            gtk4::glib::spawn_future_local(async move {
                gtk4::glib::timeout_future(Duration::from_millis(300)).await;
                let window = slot.borrow().clone().expect("the window was built");
                assert!(!window.is_visible(), "--background shows no window");
                launch_again("background").await;
                assert!(!window.is_visible(), "a --background launch shows nothing");
                launch_again("menu").await;
                assert!(window.is_visible(), "opening the app shows the window");
                window.set_visible(false);
                launch_again("menu").await;
                assert!(window.is_visible(), "a hidden window comes back");
                checked.set(true);
                application.quit();
            });
        }
        application.run_with_args(&["nextsync", "--background"]);
        assert!(checked.get());
        println!("{CHECKED}");
    }

    /// Issue #408, with real processes on a private session bus.
    #[test]
    fn a_later_launch_presents_the_window_unless_in_background() {
        let role = std::env::var(ROLE);
        if role.is_ok() {
            never_hang();
        }
        match role.as_deref() {
            Ok("primary") => running_instance(),
            Ok(role) => {
                let application = libadwaita::Application::builder()
                    .application_id(TEST_ID)
                    .build();
                connect_launch(&application, || None);
                let mut args = vec!["nextsync"];
                if role == "background" {
                    args.push("--background");
                }
                assert_eq!(
                    application.run_with_args(&args),
                    gtk4::glib::ExitCode::SUCCESS
                );
            }
            Err(_) => {
                if std::env::var_os("DISPLAY").is_none()
                    && std::env::var_os("WAYLAND_DISPLAY").is_none()
                {
                    assert!(
                        std::env::var_os("NEXTSYNC_TEST_REQUIRE_DISPLAY").is_none(),
                        "no display available, and NEXTSYNC_TEST_REQUIRE_DISPLAY is set"
                    );
                    eprintln!("skipped: no display available");
                    return;
                }
                let mut bus = Command::new("dbus-run-session");
                bus.arg("--").arg(std::env::current_exe().unwrap());
                let output = test_command(bus, "primary")
                    .output()
                    .expect("dbus-run-session is needed for this test");
                let stdout = String::from_utf8_lossy(&output.stdout);
                assert!(
                    output.status.success() && stdout.contains(CHECKED),
                    "{stdout}\n{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }

    /// Issue #408.
    #[test]
    fn only_the_first_background_activation_is_silent() {
        let background = Cell::new(true);
        assert!(!presents_window(&background));
        assert!(presents_window(&background));
        assert!(presents_window(&background));
        assert!(presents_window(&Cell::new(false)));
    }
}

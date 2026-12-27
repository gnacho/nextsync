//! Network status watcher.
//!
//! Fase 3 (Task 3.2): online/offline detection to gate syncs. Mirrors
//! `core/network.py` (Gio `NetworkMonitor` + `network-changed`): the watcher
//! subscribes to availability changes and reports the current state through a
//! callback, which the app wires to [`Scheduler::set_online`] (the scheduler
//! itself turns the restore into a [`Trigger::NetworkRestored`]).
//!
//! The probe is injectable so tests use a fake; production uses
//! [`GioNetworkProbe`].
//!
//! [`Scheduler::set_online`]: crate::core::scheduler::Scheduler::set_online
//! [`Trigger::NetworkRestored`]: crate::core::triggers::Trigger::NetworkRestored

use std::cell::RefCell;
use std::ffi::OsStr;
use std::rc::Rc;
use std::time::Duration;

use gio::prelude::*;

/// Source of network availability. Implemented by [`GioNetworkProbe`] in
/// production and by fakes in tests.
pub trait NetworkProbe {
    /// Whether the network is currently available.
    fn is_available(&self) -> bool;

    /// Whether the current connection is metered (cellular or a metered
    /// Wi-Fi). Unknown states report `false`.
    fn is_metered(&self) -> bool;

    /// Name of the Wi-Fi network currently connected, when known.
    fn wifi_ssid(&self) -> Option<String>;

    /// Read [`Self::wifi_ssid`] and hand it to `reply`. Probes that block
    /// answer later, from the caller's main context.
    fn request_wifi_ssid(&self, reply: Box<dyn FnOnce(Option<String>)>) {
        reply(self.wifi_ssid());
    }

    /// Subscribe to availability changes. Returns a token for [`Self::unsubscribe`].
    fn subscribe(&self, callback: Rc<dyn Fn(bool)>) -> u64;

    /// Stop a subscription started with [`Self::subscribe`].
    fn unsubscribe(&self, id: u64);
}

/// Parse `nmcli -t -f IN-USE,SSID dev wifi` output into the active SSID.
/// Lines look like `*:HomeNet` / ` :Other`; only the `*` row matters. Terse
/// mode writes `:` and `\` inside a value as `\:` and `\\`.
pub fn parse_active_ssid(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let (used, ssid) = line.split_once(':')?;
        let ssid = unescape_terse(ssid.trim());
        (used == "*" && !ssid.is_empty()).then_some(ssid)
    })
}

fn unescape_terse(value: &str) -> String {
    let mut chars = value.chars();
    let mut plain = String::with_capacity(value.len());
    while let Some(c) = chars.next() {
        match c {
            '\\' => plain.extend(chars.next()),
            c => plain.push(c),
        }
    }
    plain
}

/// The list NetworkManager already has: a rescan can take seconds.
const SSID_COMMAND: [&str; 9] = [
    "nmcli",
    "-t",
    "-f",
    "IN-USE,SSID",
    "dev",
    "wifi",
    "list",
    "--rescan",
    "no",
];

/// Longest wait for `nmcli`, which normally answers well within a second.
const SSID_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

fn spawn_lookup(command: &[&str]) -> Option<gio::Subprocess> {
    let argv: Vec<&OsStr> = command.iter().map(OsStr::new).collect();
    let flags = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_SILENCE;
    gio::Subprocess::newv(&argv, flags).ok()
}

/// Read the network name from a running lookup, killing it after `timeout`.
async fn read_ssid(process: gio::Subprocess, timeout: Duration) -> Option<String> {
    match glib::future_with_timeout(timeout, process.communicate_future(None)).await {
        Ok(output) => parse_active_ssid(&String::from_utf8_lossy(&output.ok()?.0?)),
        Err(_) => {
            // GLib reaps the child by itself, so this leaves no zombie.
            process.force_exit();
            None
        }
    }
}

/// Ask NetworkManager for the active Wi-Fi network without blocking a thread.
async fn query_active_ssid() -> Option<String> {
    read_ssid(spawn_lookup(&SSID_COMMAND)?, SSID_LOOKUP_TIMEOUT).await
}

/// Parse the raw `network.allowed_ssids` config value (comma separated).
/// Empty entries are dropped; comparison elsewhere is exact.
pub fn parse_allowed_ssids(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

/// [`NetworkProbe`] over the GLib `NetworkMonitor` singleton (the same signal
/// `network.py` connects to). Emits `network-changed` on the main loop.
#[derive(Debug, Default)]
pub struct GioNetworkProbe {
    monitor: Option<gio::NetworkMonitor>,
    handler: Rc<RefCell<Option<(gio::NetworkMonitor, glib::SignalHandlerId)>>>,
}

impl GioNetworkProbe {
    /// Resolve the default network monitor, if the platform provides one.
    pub fn new() -> Self {
        Self {
            monitor: Some(gio::NetworkMonitor::default()),
            handler: Rc::new(RefCell::new(None)),
        }
    }
}

impl NetworkProbe for GioNetworkProbe {
    fn is_available(&self) -> bool {
        self.monitor
            .as_ref()
            .map(|monitor| monitor.is_network_available())
            .unwrap_or(true)
    }

    fn is_metered(&self) -> bool {
        self.monitor
            .as_ref()
            .map(|monitor| monitor.is_network_metered())
            .unwrap_or(false)
    }

    fn wifi_ssid(&self) -> Option<String> {
        // GLib exposes availability and metering but not the network name;
        // NetworkManager is the source of truth on Linux desktops.
        glib::MainContext::new().block_on(query_active_ssid())
    }

    fn request_wifi_ssid(&self, reply: Box<dyn FnOnce(Option<String>)>) {
        glib::spawn_future_local(async move {
            reply(query_active_ssid().await);
        });
    }

    fn subscribe(&self, callback: Rc<dyn Fn(bool)>) -> u64 {
        let Some(monitor) = &self.monitor else {
            return 0;
        };
        let mut handler = self.handler.borrow_mut();
        if handler.is_some() {
            return 1;
        }
        let id = monitor.connect_network_changed(move |_monitor, available| {
            callback(available);
        });
        *handler = Some((monitor.clone(), id));
        1
    }

    fn unsubscribe(&self, _id: u64) {
        if let Some((monitor, id)) = self.handler.borrow_mut().take() {
            monitor.disconnect(id);
        }
    }
}

/// Watches network availability and forwards every change to a callback.
#[derive(Clone)]
pub struct NetworkWatcher {
    inner: Rc<RefCell<NetworkWatcherInner>>,
}

struct NetworkWatcherInner {
    probe: Box<dyn NetworkProbe>,
    on_change: Option<Rc<dyn Fn(bool)>>,
    on_refresh: Option<Rc<dyn Fn()>>,
    online: bool,
    subscription: Option<u64>,
}

impl NetworkWatcher {
    /// Create a watcher around the given probe.
    pub fn new(probe: Box<dyn NetworkProbe>) -> Self {
        let online = probe.is_available();
        Self {
            inner: Rc::new(RefCell::new(NetworkWatcherInner {
                probe,
                on_change: None,
                on_refresh: None,
                online,
                subscription: None,
            })),
        }
    }

    /// The Gio probe for the default network monitor.
    pub fn gio() -> Self {
        Self::new(Box::new(GioNetworkProbe::new()))
    }

    /// Set the callback that receives availability changes. The current state
    /// is reported once on [`start`](Self::start).
    pub fn set_callback(&mut self, callback: impl Fn(bool) + 'static) {
        self.inner.borrow_mut().on_change = Some(Rc::new(callback));
    }

    /// Set the callback for network changes that keep the same availability,
    /// such as a connection becoming metered.
    pub fn set_refresh_callback(&mut self, callback: impl Fn() + 'static) {
        self.inner.borrow_mut().on_refresh = Some(Rc::new(callback));
    }

    /// Whether the network is currently available.
    pub fn is_online(&self) -> bool {
        self.inner.borrow().online
    }

    /// Subscribe to the probe and report the current state immediately, like
    /// `network.py`'s `start`.
    pub fn start(&mut self) {
        let weak = Rc::downgrade(&self.inner);
        let id = {
            let inner = self.inner.borrow();
            inner.probe.subscribe(Rc::new(move |available| {
                if let Some(inner) = weak.upgrade() {
                    let mut inner = inner.borrow_mut();
                    if inner.online != available {
                        inner.online = available;
                        if let Some(callback) = &inner.on_change {
                            callback(available);
                        }
                    } else if let Some(refresh) = &inner.on_refresh {
                        refresh();
                    }
                }
            }))
        };
        let mut inner = self.inner.borrow_mut();
        inner.subscription = if id == 0 { None } else { Some(id) };
        let online = inner.online;
        if let Some(callback) = &inner.on_change {
            callback(online);
        }
    }

    /// Unsubscribe and stop reporting changes.
    pub fn stop(&mut self) {
        let mut inner = self.inner.borrow_mut();
        if let Some(id) = inner.subscription.take() {
            inner.probe.unsubscribe(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Clone, Default)]
    struct FakeNetworkProbe(Rc<RefCell<FakeNetworkProbeInner>>);

    #[derive(Default)]
    struct FakeNetworkProbeInner {
        available: bool,
        callback: Option<Rc<dyn Fn(bool)>>,
        subscribed: bool,
    }

    impl FakeNetworkProbe {
        fn simulate(&self, available: bool) {
            let callback = {
                let inner = self.0.borrow();
                inner.callback.clone()
            };
            if let Some(callback) = callback {
                callback(available);
            }
        }
    }

    impl NetworkProbe for FakeNetworkProbe {
        fn is_available(&self) -> bool {
            self.0.borrow().available
        }

        fn is_metered(&self) -> bool {
            false
        }

        fn wifi_ssid(&self) -> Option<String> {
            None
        }

        fn subscribe(&self, callback: Rc<dyn Fn(bool)>) -> u64 {
            let mut inner = self.0.borrow_mut();
            inner.callback = Some(callback);
            inner.subscribed = true;
            1
        }

        fn unsubscribe(&self, _id: u64) {
            let mut inner = self.0.borrow_mut();
            inner.callback = None;
            inner.subscribed = false;
        }
    }

    #[test]
    fn start_reports_the_current_state_immediately() {
        let probe = FakeNetworkProbe::default();
        probe.0.borrow_mut().available = true;
        let mut watcher = NetworkWatcher::new(Box::new(probe.clone()));
        let seen = Rc::new(RefCell::new(Vec::new()));
        watcher.set_callback({
            let seen = Rc::clone(&seen);
            move |online| seen.borrow_mut().push(online)
        });
        watcher.start();
        assert_eq!(*seen.borrow(), vec![true]);
        assert!(watcher.is_online());
        assert!(probe.0.borrow().subscribed);
    }

    #[test]
    fn probe_changes_are_forwarded_to_the_callback() {
        let probe = FakeNetworkProbe::default();
        probe.0.borrow_mut().available = true;
        let mut watcher = NetworkWatcher::new(Box::new(probe.clone()));
        let seen = Rc::new(RefCell::new(Vec::new()));
        watcher.set_callback({
            let seen = Rc::clone(&seen);
            move |online| seen.borrow_mut().push(online)
        });
        watcher.start();
        probe.simulate(false);
        assert_eq!(*seen.borrow(), vec![true, false]);
        assert!(!watcher.is_online());
        probe.simulate(true);
        assert_eq!(*seen.borrow(), vec![true, false, true]);
    }

    #[test]
    fn repeated_same_value_does_not_reemit() {
        let probe = FakeNetworkProbe::default();
        probe.0.borrow_mut().available = true;
        let mut watcher = NetworkWatcher::new(Box::new(probe.clone()));
        let seen = Rc::new(RefCell::new(Vec::new()));
        watcher.set_callback({
            let seen = Rc::clone(&seen);
            move |online| seen.borrow_mut().push(online)
        });
        watcher.start();
        probe.simulate(false);
        probe.simulate(false);
        assert_eq!(*seen.borrow(), vec![true, false]);
    }

    #[test]
    fn stop_unsubscribes() {
        let probe = FakeNetworkProbe::default();
        let mut watcher = NetworkWatcher::new(Box::new(probe.clone()));
        watcher.set_callback(|_| {});
        watcher.start();
        assert!(probe.0.borrow().subscribed);
        watcher.stop();
        assert!(!probe.0.borrow().subscribed);
    }

    #[test]
    fn initial_state_comes_from_the_probe() {
        let probe = FakeNetworkProbe::default();
        probe.0.borrow_mut().available = false;
        let watcher = NetworkWatcher::new(Box::new(probe));
        assert!(!watcher.is_online());
    }

    #[test]
    fn parse_active_ssid_finds_the_in_use_row() {
        assert_eq!(
            parse_active_ssid(" :CoffeeShop\n*:HomeNet\n :Other\n"),
            Some("HomeNet".to_owned())
        );
        assert_eq!(parse_active_ssid(" :CoffeeShop\n :Other\n"), None);
        assert_eq!(parse_active_ssid("*:\n"), None);
        assert_eq!(parse_active_ssid(""), None);
    }

    #[test]
    fn parse_active_ssid_undoes_the_terse_escaping() {
        assert_eq!(
            parse_active_ssid("*:Home\\:5G\n"),
            Some("Home:5G".to_owned())
        );
        assert_eq!(
            parse_active_ssid("*:back\\\\slash\n"),
            Some("back\\slash".to_owned())
        );
    }

    #[test]
    fn parse_allowed_ssids_drops_empty_entries() {
        assert_eq!(
            parse_allowed_ssids(" Home , Work ,, Gym "),
            vec!["Home".to_owned(), "Work".to_owned(), "Gym".to_owned()]
        );
        assert!(parse_allowed_ssids("").is_empty());
        assert!(parse_allowed_ssids(" , ").is_empty());
    }

    fn read(command: &[&str], timeout: Duration) -> (gio::Subprocess, Option<String>) {
        let process = spawn_lookup(command).unwrap();
        let ssid = glib::MainContext::new().block_on(read_ssid(process.clone(), timeout));
        process.wait(gio::Cancellable::NONE).unwrap();
        (process, ssid)
    }

    #[test]
    fn a_lookup_reads_the_name_from_the_command_output() {
        let (_, ssid) = read(&["printf", " :Other\n*:HomeNet\n"], Duration::from_secs(60));
        assert_eq!(ssid.as_deref(), Some("HomeNet"));
    }

    #[test]
    fn a_lookup_that_hangs_is_killed_and_has_no_name() {
        let (process, ssid) = read(&["sleep", "20"], Duration::from_millis(50));
        assert_eq!(ssid, None);
        assert!(process.has_signaled(), "the command was left running");
    }
}

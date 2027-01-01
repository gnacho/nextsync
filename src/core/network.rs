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
use std::rc::Rc;
use std::time::Duration;

use gio::prelude::*;

/// The Wi-Fi name could not be read (error, timeout or no NetworkManager), so
/// asking again later may answer. Not the same as reading that there is none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SsidUnreadable;

/// Name of the connected Wi-Fi network, `None` when there is none to name.
pub type WifiName = Result<Option<String>, SsidUnreadable>;

/// Source of network availability. Implemented by [`GioNetworkProbe`] in
/// production and by fakes in tests.
pub trait NetworkProbe {
    /// Whether the network is currently available.
    fn is_available(&self) -> bool;

    /// Whether the current connection is metered (cellular or a metered
    /// Wi-Fi). Unknown states report `false`.
    fn is_metered(&self) -> bool;

    /// Name of the Wi-Fi network currently connected.
    fn wifi_ssid(&self) -> WifiName;

    /// Read [`Self::wifi_ssid`] and hand it to `reply`. Probes that block
    /// answer later, from the caller's main context.
    fn request_wifi_ssid(&self, reply: Box<dyn FnOnce(WifiName)>) {
        reply(self.wifi_ssid());
    }

    /// Subscribe to availability changes. Returns a token for [`Self::unsubscribe`].
    fn subscribe(&self, callback: Rc<dyn Fn(bool)>) -> u64;

    /// Stop a subscription started with [`Self::subscribe`].
    fn unsubscribe(&self, id: u64);
}

/// NetworkManager D-Bus service, object and interfaces used to read the
/// active Wi-Fi name (issue #435). Reading over D-Bus works inside the
/// Flatpak sandbox once the manifest grants `--system-talk-name`, unlike
/// spawning `nmcli`, which is not present in the runtime.
const NM_BUS_NAME: &str = "org.freedesktop.NetworkManager";
const NM_OBJECT_PATH: &str = "/org/freedesktop/NetworkManager";
const NM_INTERFACE: &str = "org.freedesktop.NetworkManager";
const NM_DEVICE_INTERFACE: &str = "org.freedesktop.NetworkManager.Device";
const NM_WIRELESS_INTERFACE: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const NM_ACCESS_POINT_INTERFACE: &str = "org.freedesktop.NetworkManager.AccessPoint";
const DBUS_PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

/// `NMDeviceType` value for a Wi-Fi (802.11) device.
const NM_DEVICE_TYPE_WIFI: u32 = 2;

/// The object path NetworkManager uses for "no such object".
const NO_OBJECT: &str = "/";

/// Longest wait for the NetworkManager query, which normally answers in well
/// under a second.
const SSID_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Decode the raw SSID bytes NetworkManager reports into a name. SSIDs are
/// arbitrary bytes, so a hidden or non-UTF-8 network has no usable name.
fn decode_ssid(bytes: &[u8]) -> Option<String> {
    let name = String::from_utf8(bytes.to_vec()).ok()?;
    (!name.is_empty()).then_some(name)
}

/// Whether `object` is a real D-Bus object path (not the `/` placeholder).
fn is_object(object: &str) -> bool {
    object != NO_OBJECT
}

/// Snapshot of one device as reported by NetworkManager.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeviceState {
    device_type: u32,
    active_connection: String,
    active_access_point: String,
}

/// Access point of the first Wi-Fi device with an active connection, or
/// `None` when no Wi-Fi device is connected.
fn active_access_point(devices: &[DeviceState]) -> Option<&str> {
    devices
        .iter()
        .find(|device| {
            device.device_type == NM_DEVICE_TYPE_WIFI
                && is_object(&device.active_connection)
                && is_object(&device.active_access_point)
        })
        .map(|device| device.active_access_point.as_str())
}

/// Access point to read the name from. `missed` says some device could not be
/// read, and then "no connected Wi-Fi" is not a trustworthy answer.
fn connected_access_point(
    devices: &[DeviceState],
    missed: bool,
) -> Result<Option<&str>, SsidUnreadable> {
    match active_access_point(devices) {
        None if missed => Err(SsidUnreadable),
        found => Ok(found),
    }
}

/// Read one NetworkManager property over D-Bus as `T`, or `None` on any
/// error. The reply is a `(v)` tuple: a single variant holding the value.
async fn read_property<T: FromVariant>(
    connection: &gio::DBusConnection,
    interface: &str,
    path: &str,
    property: &str,
) -> Option<T> {
    let reply = connection
        .call_future(
            Some(NM_BUS_NAME),
            path,
            DBUS_PROPERTIES_INTERFACE,
            "Get",
            Some(&(interface, property).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            SSID_LOOKUP_TIMEOUT.as_millis() as i32,
        )
        .await
        .ok()?;
    reply.try_child_value(0)?.as_variant()?.get()
}

/// Ask NetworkManager for the active Wi-Fi network without blocking a thread.
async fn query_active_ssid() -> WifiName {
    glib::future_with_timeout(SSID_LOOKUP_TIMEOUT, query_active_ssid_inner())
        .await
        .unwrap_or(Err(SsidUnreadable))
}

/// The actual D-Bus walk: list devices, pick the active Wi-Fi device, and
/// read its access point SSID.
async fn query_active_ssid_inner() -> WifiName {
    let connection = gio::bus_get_future(gio::BusType::System)
        .await
        .map_err(|_| SsidUnreadable)?;

    let reply = connection
        .call_future(
            Some(NM_BUS_NAME),
            NM_OBJECT_PATH,
            NM_INTERFACE,
            "GetDevices",
            None,
            None,
            gio::DBusCallFlags::NONE,
            SSID_LOOKUP_TIMEOUT.as_millis() as i32,
        )
        .await
        .map_err(|_| SsidUnreadable)?;
    let device_paths: Vec<String> = reply
        .try_child_value(0)
        .and_then(|paths| paths.get())
        .ok_or(SsidUnreadable)?;

    let mut devices = Vec::with_capacity(device_paths.len());
    let mut missed = false;
    for path in device_paths {
        // A device can disappear mid-query (unplugged, deactivated); skip it
        // instead of losing the name of the active network.
        let Some(device_type) =
            read_property::<u32>(&connection, NM_DEVICE_INTERFACE, &path, "DeviceType").await
        else {
            missed = true;
            continue;
        };
        let Some(active_connection) =
            read_property::<String>(&connection, NM_DEVICE_INTERFACE, &path, "ActiveConnection")
                .await
        else {
            missed = true;
            continue;
        };
        let active_access_point = if device_type == NM_DEVICE_TYPE_WIFI {
            let Some(access_point) = read_property::<String>(
                &connection,
                NM_WIRELESS_INTERFACE,
                &path,
                "ActiveAccessPoint",
            )
            .await
            else {
                missed = true;
                continue;
            };
            access_point
        } else {
            NO_OBJECT.to_owned()
        };
        devices.push(DeviceState {
            device_type,
            active_connection,
            active_access_point,
        });
    }

    let Some(access_point) = connected_access_point(&devices, missed)? else {
        return Ok(None);
    };
    let ssid =
        read_property::<Vec<u8>>(&connection, NM_ACCESS_POINT_INTERFACE, access_point, "Ssid")
            .await
            .ok_or(SsidUnreadable)?;
    Ok(decode_ssid(&ssid))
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

    fn wifi_ssid(&self) -> WifiName {
        // GLib exposes availability and metering but not the network name;
        // NetworkManager is the source of truth on Linux desktops, read over
        // D-Bus so it also works from the Flatpak sandbox.
        glib::MainContext::new().block_on(query_active_ssid())
    }

    fn request_wifi_ssid(&self, reply: Box<dyn FnOnce(WifiName)>) {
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

        fn wifi_ssid(&self) -> WifiName {
            Ok(None)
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
    fn decode_ssid_turns_bytes_into_the_network_name() {
        assert_eq!(decode_ssid(b"HomeNet"), Some("HomeNet".to_owned()));
        // The name is arbitrary bytes, so characters the old nmcli parser had
        // to unescape come through untouched.
        assert_eq!(decode_ssid(b"Home:5G"), Some("Home:5G".to_owned()));
    }

    #[test]
    fn decode_ssid_rejects_empty_and_non_utf8() {
        assert_eq!(decode_ssid(b""), None);
        assert_eq!(decode_ssid(b"\xff\xfe"), None);
    }

    #[test]
    fn active_access_point_prefers_the_connected_wifi_device() {
        let devices = vec![
            DeviceState {
                device_type: 1,
                active_connection: "/ac/eth".to_owned(),
                active_access_point: "/ap/eth".to_owned(),
            },
            DeviceState {
                device_type: NM_DEVICE_TYPE_WIFI,
                active_connection: NO_OBJECT.to_owned(),
                active_access_point: "/ap/1".to_owned(),
            },
            DeviceState {
                device_type: NM_DEVICE_TYPE_WIFI,
                active_connection: "/ac/wifi".to_owned(),
                active_access_point: "/ap/2".to_owned(),
            },
        ];
        assert_eq!(active_access_point(&devices), Some("/ap/2"));
    }

    #[test]
    fn active_access_point_is_none_without_a_connected_wifi_device() {
        let devices = vec![
            DeviceState {
                device_type: NM_DEVICE_TYPE_WIFI,
                active_connection: NO_OBJECT.to_owned(),
                active_access_point: "/ap/1".to_owned(),
            },
            DeviceState {
                device_type: NM_DEVICE_TYPE_WIFI,
                active_connection: "/ac/wifi".to_owned(),
                active_access_point: NO_OBJECT.to_owned(),
            },
        ];
        assert_eq!(active_access_point(&devices), None);
        assert_eq!(active_access_point(&[]), None);
    }

    #[test]
    fn a_missed_device_makes_no_wifi_unreadable() {
        let connected = [DeviceState {
            device_type: NM_DEVICE_TYPE_WIFI,
            active_connection: "/ac/wifi".to_owned(),
            active_access_point: "/ap/1".to_owned(),
        }];
        assert_eq!(connected_access_point(&[], false), Ok(None));
        assert_eq!(connected_access_point(&[], true), Err(SsidUnreadable));
        assert_eq!(connected_access_point(&connected, true), Ok(Some("/ap/1")));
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
}

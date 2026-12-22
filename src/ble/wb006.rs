//! The Bluetooth layer over `webbluetooth` 0.0.6. See [`super`] for the contract.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::Result;
use uuid::Uuid;
use webbluetooth::chooser::Candidate;
use webbluetooth::stream::{select_all, BoxStream, StreamExt};
use webbluetooth::{
    Bluetooth, BluetoothDevice, DeviceFilter, Grant, LeScanOptions, RemoteGattCharacteristic,
    RemoteGattServer,
};

use super::{Filter, Sighting};

// The adapter session is `Bluetooth::shared()`: one per process, cloned by
// every caller. It has to be shared, because a device is only usable through
// the session that found it, and a caller may well scan with one client and
// connect with another.
//
// `Uuid`s are passed to webbluetooth as they are, without conversion, through
// its `uuid` feature.

fn device_filter(filter: &Filter) -> Result<DeviceFilter> {
    let mut f = DeviceFilter::new();
    if let Some(service) = filter.service {
        f = f.service(service)?;
    }
    if let Some(prefix) = &filter.name_prefix {
        f = f.name_prefix(prefix);
    }
    Ok(f)
}

// ── Adapter ───────────────────────────────────────────────────────────────────

/// Scan options matching any of `filters`.
fn scan_options(filters: &[Filter]) -> Result<LeScanOptions> {
    let mut options = LeScanOptions::new();
    for filter in filters {
        options = options.filter(device_filter(filter)?);
    }
    Ok(options)
}

// ── Sightings ─────────────────────────────────────────────────────────────────
//
// For a crate that matches on more than a scan filter can say (a substring of
// the name, manufacturer data), and so takes every advertisement in, merges
// them per device, and decides afterwards.

fn sighting(candidate: &Candidate) -> Sighting {
    let adv = &candidate.advertisement;
    Sighting {
        id: candidate.id.clone(),
        name: candidate.name.clone().or_else(|| adv.local_name.clone()),
        services: adv
            .service_uuids
            .iter()
            .chain(&adv.overflow_service_uuids)
            .map(|u| Uuid::from(*u))
            .collect(),
        manufacturer_data: adv
            .manufacturer_data
            .iter()
            .map(|(company, data)| (*company, data.clone()))
            .collect(),
    }
}

/// Advertisements matching any of `filters`, or every one when there are
/// none; repeats kept, so a name or manufacturer data sent in a later packet
/// is not lost.
fn sighting_options(filters: &[Filter]) -> Result<LeScanOptions> {
    let options = if filters.is_empty() {
        LeScanOptions::accept_all_advertisements()
    } else {
        scan_options(filters)?
    };
    Ok(options
        .keep_repeated_devices(true)
        // Manufacturer data is outside what a grant covers; the
        // `unrestricted` feature lets a scan report it.
        .accept_all_manufacturer_data())
}

/// Every device seen in `window`, its advertisements merged.
pub(crate) async fn sightings(filters: &[Filter], window: Duration) -> Result<Vec<Sighting>> {
    let mut scan = Bluetooth::shared()
        .request_le_scan(sighting_options(filters)?)
        .await?;
    let mut seen: BTreeMap<String, Candidate> = BTreeMap::new();
    let _ = tokio::time::timeout(window, async {
        while let Some(candidate) = scan.next().await {
            match seen.get_mut(&candidate.id) {
                Some(known) => known.merge(candidate),
                None => {
                    seen.insert(candidate.id.clone(), candidate);
                }
            }
        }
    })
    .await;
    scan.stop(); // stop the radio before connecting to anything
    Ok(seen.values().map(sighting).collect())
}

/// The first device `accept` takes, within `timeout`. `accept` sees each
/// device's merged advertisements every time one arrives, and whether this
/// is the device's first.
pub(crate) async fn first_sighting(
    filters: &[Filter],
    timeout: Duration,
    mut accept: impl FnMut(&Sighting, bool) -> bool,
) -> Result<Option<Sighting>> {
    let mut scan = Bluetooth::shared()
        .request_le_scan(sighting_options(filters)?)
        .await?;
    let mut seen: BTreeMap<String, Candidate> = BTreeMap::new();
    let found = tokio::time::timeout(timeout, async {
        while let Some(candidate) = scan.next().await {
            let id = candidate.id.clone();
            let first = !seen.contains_key(&id);
            match seen.get_mut(&id) {
                Some(known) => known.merge(candidate),
                None => {
                    seen.insert(id.clone(), candidate);
                }
            }
            let merged = sighting(&seen[&id]);
            if accept(&merged, first) {
                return Some(merged);
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    scan.stop();
    Ok(found)
}

/// A device known by its id, granted every service it has.
pub(crate) async fn adopt_unrestricted(id: &str) -> Result<Device> {
    let device = Bluetooth::shared()
        .adopt_device(id, Grant::all_services())
        .await?;
    Ok(Device(device))
}

// ── Device and GATT ───────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub(crate) struct Device(BluetoothDevice);

impl Device {
    pub fn id(&self) -> String {
        self.0.id().to_owned()
    }

    /// The Bluetooth address, where the platform exposes one.
    pub fn address(&self) -> Option<String> {
        self.0.address()
    }

    pub fn connected(&self) -> bool {
        self.0.gatt().connected()
    }

    /// No deadline of its own: it waits for the device to come into range for
    /// as long as that takes.
    pub async fn connect(&self) -> Result<()> {
        Ok(self.0.gatt().connect().await?)
    }

    pub fn link(&self) -> Link {
        Link(self.0.gatt())
    }
}

#[derive(Clone)]
pub(crate) struct Link(RemoteGattServer);

impl Link {
    /// Drops the link and waits until the platform reports it down.
    pub async fn disconnect_and_wait(&self) {
        self.0.disconnect_and_wait().await;
    }

    /// Every characteristic of every service the grant covers.
    pub async fn characteristics(&self) -> Result<Vec<Char>> {
        let chars = self.0.get_characteristics().await?;
        Ok(chars.into_iter().map(Char).collect())
    }
}

#[derive(Clone)]
pub(crate) struct Char(RemoteGattCharacteristic);

impl Char {
    pub fn uuid(&self) -> Uuid {
        Uuid::from(*self.0.uuid())
    }

    /// Whether it can notify or indicate.
    pub fn can_notify(&self) -> bool {
        let properties = self.0.properties();
        properties.notify() || properties.indicate()
    }

    /// Subscribes, and tags each value with this characteristic's UUID.
    pub async fn notifications(&self) -> Result<Notifications> {
        let uuid = self.uuid();
        let values = self.0.start_notifications().await?;
        Ok(Notifications(
            values.map(move |value| (uuid, value)).boxed(),
        ))
    }

    /// An acknowledged write.
    pub async fn write(&self, value: &[u8]) -> Result<()> {
        Ok(self.0.write_value_with_response(value).await?)
    }
}

pub(crate) struct Notifications(BoxStream<'static, (Uuid, Vec<u8>)>);

impl Notifications {
    pub async fn next(&mut self) -> Option<(Uuid, Vec<u8>)> {
        self.0.next().await
    }

    /// One stream of everything `streams` carry, ending when all of them have.
    pub fn merge(streams: Vec<Notifications>) -> Notifications {
        Notifications(select_all(streams.into_iter().map(|s| s.0)).boxed())
    }
}

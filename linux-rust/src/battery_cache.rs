//! Last known battery levels, kept across connections and restarts.
//!
//! AirPods only report a level while they have something to say: adverts stop
//! soon after the lid closes, and the case has no radio of its own (a bud
//! sitting in it relays its level). So every reading, from the LE adverts or
//! the connected channel, is remembered here with the time it was seen, and
//! shown with its age once it is no longer current.

use crate::bluetooth::aacp::{BatteryComponent, BatteryInfo, BatteryStatus};
use crate::ui::messages::BluetoothUIMessage;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::UnboundedSender;

/// A reading younger than this is shown without an age.
const FRESH_SECS: u64 = 120;
/// Unchanged readings still refresh the timestamp on disk this often, so the
/// age shown after a restart is about right.
const SAVE_INTERVAL_SECS: u64 = 300;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Seen {
    level: u8,
    charging: bool,
    /// Unix seconds.
    at: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct DeviceBattery {
    #[serde(default)]
    headphone: Option<Seen>,
    #[serde(default)]
    left: Option<Seen>,
    #[serde(default)]
    right: Option<Seen>,
    #[serde(default)]
    case: Option<Seen>,
}

impl DeviceBattery {
    fn slot(&mut self, component: BatteryComponent) -> &mut Option<Seen> {
        match component {
            BatteryComponent::Headphone => &mut self.headphone,
            BatteryComponent::Left => &mut self.left,
            BatteryComponent::Right => &mut self.right,
            BatteryComponent::Case => &mut self.case,
        }
    }

    fn newest(&self) -> u64 {
        [self.headphone, self.left, self.right, self.case]
            .iter()
            .flatten()
            .map(|s| s.at)
            .max()
            .unwrap_or(0)
    }
}

struct Store {
    devices: HashMap<String, DeviceBattery>,
    saved_at: u64,
}

fn path() -> PathBuf {
    crate::utils::get_devices_path().with_file_name("battery.json")
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

static STORE: LazyLock<Mutex<Store>> = LazyLock::new(|| {
    let devices = std::fs::read_to_string(path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    Mutex::new(Store {
        devices,
        saved_at: 0,
    })
});

static NOTIFY: OnceLock<UnboundedSender<BluetoothUIMessage>> = OnceLock::new();

/// The window redraws when it gets a message; send it one whenever a level changes.
pub fn set_notifier(tx: UnboundedSender<BluetoothUIMessage>) {
    let _ = NOTIFY.set(tx);
}

/// Remember readings for `mac`. Components reported as disconnected are
/// skipped: an unknown level never replaces a known one.
pub fn record(mac: &str, readings: &[BatteryInfo]) {
    let now = now();
    let mut changed = false;
    let mut any = false;
    let mut store = STORE.lock().unwrap();
    for r in readings {
        if r.status == BatteryStatus::Disconnected || r.level > 100 {
            continue;
        }
        any = true;
        let charging = r.status == BatteryStatus::Charging;
        let slot = store
            .devices
            .entry(mac.to_string())
            .or_default()
            .slot(r.component);
        changed |= slot.is_none_or(|s| s.level != r.level || s.charging != charging);
        *slot = Some(Seen {
            level: r.level,
            charging,
            at: now,
        });
    }
    if !any {
        return;
    }
    if changed || now.saturating_sub(store.saved_at) >= SAVE_INTERVAL_SECS {
        store.saved_at = now;
        match serde_json::to_string(&store.devices) {
            Ok(json) => {
                if let Err(e) = crate::utils::write_atomic(&path(), json.as_bytes()) {
                    log::warn!("Failed to save battery levels: {}", e);
                }
            }
            Err(e) => log::warn!("Failed to serialize battery levels: {}", e),
        }
    }
    drop(store);
    if changed && let Some(tx) = NOTIFY.get() {
        let _ = tx.send(BluetoothUIMessage::NoOp);
    }
}

/// Whether anything is remembered for `mac`.
pub fn knows(mac: &str) -> bool {
    STORE.lock().unwrap().devices.contains_key(mac)
}

/// The device with the most recent reading.
pub fn latest_device() -> Option<String> {
    let store = STORE.lock().unwrap();
    store
        .devices
        .iter()
        .max_by_key(|(_, d)| d.newest())
        .map(|(mac, _)| mac.clone())
}

/// How each component is labelled in a summary; each label includes whatever
/// separates it from the value.
pub struct Labels<'a> {
    pub headphone: &'a str,
    pub left: &'a str,
    pub right: &'a str,
    pub case: &'a str,
    pub charging: &'a str,
}

struct Reading {
    level: u8,
    charging: bool,
    /// Seconds since it was seen; `None` for a live value.
    age: Option<u64>,
}

fn format_age(secs: u64) -> String {
    match secs {
        0..3600 => format!("{} min ago", secs / 60),
        3600..172_800 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86_400),
    }
}

/// One line with the levels of `mac`. `live` are the readings of the current
/// connection (empty when not connected); what they don't cover comes from the
/// remembered values, with their age once they are no longer fresh.
pub fn summary(mac: &str, live: &[BatteryInfo], labels: &Labels) -> String {
    let cached = STORE
        .lock()
        .unwrap()
        .devices
        .get(mac)
        .cloned()
        .unwrap_or_default();
    format_summary(&cached, live, labels, now())
}

fn format_summary(
    cached: &DeviceBattery,
    live: &[BatteryInfo],
    labels: &Labels,
    now: u64,
) -> String {
    let reading = |component: BatteryComponent, seen: Option<Seen>| -> Option<Reading> {
        live.iter()
            .find(|b| b.component == component && b.status != BatteryStatus::Disconnected)
            .map(|b| Reading {
                level: b.level,
                charging: b.status == BatteryStatus::Charging,
                age: None,
            })
            .or_else(|| {
                seen.map(|s| Reading {
                    level: s.level,
                    charging: s.charging,
                    age: Some(now.saturating_sub(s.at)),
                })
            })
    };

    let headphone = reading(BatteryComponent::Headphone, cached.headphone);
    let parts: Vec<(&str, Option<Reading>)> = if headphone.is_some() {
        vec![(labels.headphone, headphone)]
    } else {
        vec![
            (labels.left, reading(BatteryComponent::Left, cached.left)),
            (labels.right, reading(BatteryComponent::Right, cached.right)),
            (labels.case, reading(BatteryComponent::Case, cached.case)),
        ]
    };

    // The age of each known part, if it is old enough to mention.
    let ages: Vec<Option<String>> = parts
        .iter()
        .filter_map(|(_, r)| r.as_ref())
        .map(|r| r.age.filter(|a| *a >= FRESH_SECS).map(format_age))
        .collect();
    // When every level is equally old, say so once at the end.
    let shared_age = match ages.first() {
        Some(Some(first)) if ages.iter().all(|a| a.as_ref() == Some(first)) => {
            Some(first.clone())
        }
        _ => None,
    };

    let mut line = parts
        .iter()
        .map(|(label, r)| match r {
            None => format!("{}-", label),
            Some(r) => {
                let stale = r.age.is_some_and(|a| a >= FRESH_SECS);
                // Whether it was charging back then says nothing about now.
                let charging = if r.charging && !stale {
                    labels.charging
                } else {
                    ""
                };
                let age = match (&shared_age, r.age) {
                    (None, Some(a)) if stale => format!(" ({})", format_age(a)),
                    _ => String::new(),
                };
                format!("{}{}%{}{}", label, r.level, charging, age)
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    if let Some(age) = shared_age {
        line.push_str(&format!(" · {}", age));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    const LABELS: Labels = Labels {
        headphone: "H: ",
        left: "L: ",
        right: "R: ",
        case: "C: ",
        charging: "+",
    };

    fn seen(level: u8, at: u64) -> Option<Seen> {
        Some(Seen {
            level,
            charging: true,
            at,
        })
    }

    #[test]
    fn shared_age_is_said_once() {
        let cached = DeviceBattery {
            left: seen(80, 1000),
            right: seen(75, 990),
            case: seen(60, 1000),
            ..Default::default()
        };
        assert_eq!(
            format_summary(&cached, &[], &LABELS, 1000 + 7200),
            "L: 80% R: 75% C: 60% · 2 h ago"
        );
    }

    #[test]
    fn live_values_cover_for_cache_and_stale_ones_get_an_age() {
        let cached = DeviceBattery {
            left: seen(10, 0),
            case: seen(60, 0),
            ..Default::default()
        };
        let live = [
            BatteryInfo {
                component: BatteryComponent::Left,
                level: 90,
                status: BatteryStatus::Charging,
            },
            BatteryInfo {
                component: BatteryComponent::Case,
                level: 0,
                status: BatteryStatus::Disconnected,
            },
        ];
        assert_eq!(
            format_summary(&cached, &live, &LABELS, 600),
            "L: 90%+ R: - C: 60% (10 min ago)"
        );
    }

    #[test]
    fn fresh_cache_has_no_age() {
        let cached = DeviceBattery {
            headphone: seen(50, 100),
            ..Default::default()
        };
        assert_eq!(format_summary(&cached, &[], &LABELS, 130), "H: 50%+");
    }
}
